# keydock

keydock is a Windows 10 and 11 x64 tray app that blocks a laptop's built-in keyboard while an allowlisted external keyboard is connected. It reacts within a few seconds when you plug a keyboard in or out.

## Install

1. Download `keydock-<version>-x64.zip` from the [latest release](https://github.com/fernandwill/keydock/releases/latest). Unzip it to a folder that you will keep, because **Start at login** starts keydock from there.
2. Open a terminal as administrator in that folder and run `.\install-interception.exe /install`. This installs the Interception driver, which is free for non-commercial use only (see [Driver](#driver)).
3. Restart Windows.
4. Run `keydock.exe`. The file is not signed, so Windows can ask you to confirm the first start.
5. Right-click the keyboard icon in the notification area, open **Keyboards**, and check your external keyboard.

## Use keydock

Look for the keyboard icon in the Windows notification area (check hidden icons if necessary). It has a red slash while keydock blocks the built-in keyboard. Hover over it to see its state: `keydock: blocking the built-in keyboard for <keyboard>`, `keydock: inactive` and the reason, `keydock: paused`, or `keydock: built-in keyboard on until the next connect`. The reason is `no keyboard checked in the menu`, `no checked keyboard connected`, or `no Interception slot for <keyboard>` (see the known limit below). Without a reason, keydock cannot block at all, and the menu or an error notification says why. Right-click to see the **Keyboards** submenu. It lists the connected keyboards. A checked keyboard that is not connected stays in the list, for example as `3434:0351 (not connected)`, so you can uncheck it. Every keyboard that Windows counts as part of the PC is listed as `Built-in keyboard` and cannot be checked; keydock blocks all of them. Each external keyboard model has a checkbox labeled with the name it reports and its VID:PID, for example `Keychron V5 (3434:0351)`, or with its VID:PID and hardware ID if it reports no name; check the keyboards that should trigger the block. The block starts or stops at once when you click. keydock saves the checked list to `%APPDATA%\keydock\config.toml` when you click. If that file cannot be read, the menu says so and keydock does not overwrite it. If the Interception DLL or driver is missing, one disabled item says so instead of the submenu. At startup keydock also shows an error notification when the DLL or driver is missing or it finds no blockable built-in keyboard. **Pause keydock** keeps the built-in keyboard on until you click it again, also after a restart. **Re-enable until next connect** turns the built-in keyboard on until an allowlisted keyboard is plugged in again. Ctrl+Alt+K on the blocked built-in keyboard does the same when you release K (the key at K's place on a QWERTY keyboard). **Start at login** makes Windows start this `keydock.exe` when you sign in (a per-user `Run` registry value, no admin rights). If you move keydock's folder, or switch keydock off in Task Manager or Settings, the item shows unchecked; check it again. Choose **Quit** to exit; the built-in keyboard works again at once, and also if keydock crashes or is killed. There is no application window. Only one keydock runs per Windows session: if keydock is already running, a second start exits at once with no message.

**Known limit:** the Interception driver hands out a limited number of device slots per Windows session, and every keyboard connection uses new ones (the Keychron used two per connection on the development laptop). When they run out, a newly connected keyboard is listed by Windows but types nothing, with or without keydock running. keydock then shows `<VID:PID>: no Interception slot yet; if this stays, restart Windows` and does not block the built-in keyboard. For a second or two after you plug a keyboard in, keydock can show this message even when slots are free, because the driver is slow to list the keyboard. If a checked keyboard still has no slot after about 5 seconds, keydock also shows an error notification. Restart Windows to get the slots back.

**Known limit:** keydock counts a keyboard as connected while Windows lists it. A wireless keyboard's USB receiver stays listed when the keyboard is off or its battery is empty, so if you allowlist the receiver, the built-in keyboard stays blocked. Press Ctrl+Alt+K on the built-in keyboard, or use the touchpad to choose **Re-enable until next connect** or **Pause keydock**. The built-in keyboard always works while Windows is locked, so you can still sign in. Some Bluetooth LE keyboards may also stay listed while disconnected.

## Update notice

About 60 seconds after it starts, and then every 24 hours, keydock asks GitHub for the latest release of this repository (`api.github.com/repos/<owner>/keydock/releases/latest`, User-Agent `keydock/<version>`). It sends nothing else. If the release is newer than the running version, the tray menu shows **Update available: vX.Y.Z**, which opens the release page, and the tooltip says so too. If the check fails, the menu shows an **Update check failed** item with the reason, which also opens the release page, and keydock tries again after an hour. keydock never downloads or installs anything itself.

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

The `test` workflow runs the unit tests and clippy and builds the release zip on every push to a branch. To release, set `version` in `Cargo.toml` and run `cargo build`, so `Cargo.lock` records the new version: the workflow builds with `--locked` and stops if the lock file is out of date. Commit both files, then push a matching tag (for example `v0.2.0`). The `release` workflow checks that the tag matches the version, runs the unit tests, builds keydock, runs `scripts/package-release.sh` to download Interception at a pinned SHA-256, and publishes `keydock-<tag>-x64.zip` as a GitHub release. To build the zip locally, run `cargo build --release --locked` and then `bash scripts/package-release.sh v0.1.0`.
