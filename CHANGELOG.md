# Changelog

All notable changes to MouseX are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.7.0] - 2026-12-30

### Added

- Windows, experimental: Ctrl+Alt+Shift+arrow sends the active window to the nearest computer on that side of your desk that can receive it, following **Arrange screens**; from the other computer, the arrow that points to the main one brings it back. Only the main computer needs this version. An arrow with no such computer still reaches the program you are using (code editors select columns with these keys).

## [1.6.0] - 2026-12-24

### Added

- Windows, experimental: use a window of one computer on the other. Press Ctrl+Alt+Shift+Enter to send the active window; both computers need this version. The program keeps running where it was; the other computer shows it live, with mouse, keyboard, menus and dialogs. **Give back** (or the same shortcut) returns it, choosing it in the taskbar of its own computer does too, and the X asks the real window to close. If the connection drops, the window goes back to its computer and is never closed. `mousex windows off` turns the feature off on a computer.

## [1.5.9] - 2026-12-23

### Changed

- The updater can now install a program added in a later version. Until now it only copied the files the installed version already knew, so a new one would have arrived one update late. Nothing changes in use yet; this prepares moving a window to another computer, which is still in development.
- Updated dependencies, including the TLS library (rustls) and the screen editor.

## [1.5.8] - 2026-11-09

### Fixed

- Linux main computer: allowing the input capture could crash gnome-shell 46 (SIGSEGV) and end the session, back to the login screen. The pointer barriers changed right after the capture was enabled, as soon as the other computer reported its screens. The barriers follow the saved layout again, so connecting changes nothing; a layout change waits until the capture has been enabled for 3 s, and an empty barrier list is never sent (the capture is disabled instead).
- Dragging a file from another computer towards the main computer no longer stops MouseX from crossing. While a mouse button is held, the cursor stays on the computer where the button went down, as it already did on the way in. Before, the cursor came back with the button held, the server never saw it released, and every later crossing was refused until a restart.
- Linux main computer: the keyboard and mouse can no longer be left captured with nobody forwarding them, which needed a hard reset. If, after an edge hit, the agent does not take it or no input arrives within 3 s, or the agent's loop stops for 6 s with the cursor on another computer, they go back to the desktop; every portal call there has a 3 s deadline, after which the agent restarts and the desktop gets them back.

## [1.5.7] - 2026-11-09

### Fixed

- The main computer log no longer gets a "barrier at … stayed on this computer" line for every mouse move at the edge: at most one per second, with the number left out ("(+N more)"). That line was ~99% of the log, which rotates at 1 MB, so the history of disconnects and reconnects was lost in about an hour.

## [1.5.6] - 2026-11-06

### Fixed

- The main computer notices when another computer stops getting or applying the keyboard and mouse while the connection is still up, and reconnects it (a computer that only lost some motion packets while you stopped moving the mouse is not counted): it comes back by itself in about a second, with no agent restart (on GNOME a restart asks again to allow the capture). The main computer pings every 2 s; a computer that answered before and stays silent for 8 s, or answers twice with the mouse motion stuck behind what was sent, is reconnected. Motion that cannot be sent (the screen under the cursor is not among that computer's screens) also triggers it, even with computers on older versions, which do not answer the ping. The log says why ("… stopped answering for 8 s; reconnecting it") and when a computer's screens change.
- Linux main computer: a screen the other computer no longer reports (an external monitor unplugged from it) no longer leaves a pointer barrier on the edge it was next to. The barriers follow the screens each computer reported the last time it connected, so reconnecting still does not move them.

## [1.5.5] - 2026-11-06

### Fixed

- Mac and Linux: the `mousex` command now works in any new terminal. Every time the agent starts (and every update restarts it) it checks that `~/.local/bin/mousex` points to the installed program and that `~/.local/bin` is on the shell `PATH`, adding both if missing. It never overwrites a `mousex` you put there yourself. Windows already did this.

## [1.5.4] - 2026-11-06

### Fixed

- `mousex-agent --version` (and `-V`) now prints the version and exits. Before, it started a second agent with the same identity, which kept disconnecting the running one.

## [1.5.3] - 2026-10-30

### Fixed

- Windows: Num Lock works on the remote computer again. The key was sent with a code Windows does not recognize and was silently dropped. Pause, which shares the same code, no longer turns into Num Lock.

## [1.5.2] - 2026-10-29

### Fixed

- The cursor no longer gets stuck when a computer in the middle of the layout is turned off. With a layout like main computer → Mac → Windows notebook, turning the Mac off left the notebook unreachable; the cursor now passes through the screens of the computer that is off and lands on the next connected one, and comes back the same way.

## [1.5.1] - 2026-10-28

### Changed

- Sergio Goncalves Neto Junior (@mad-pro) is listed as an author, in the About window and in a new Authors section of the README.

### Fixed

- Copy and paste now reaches computers that are not next to the one where the copy was made. With a layout like main computer → Mac → Windows notebook, a copy made on the main computer stopped at the Mac, and a copy made on the notebook never reached the main computer.
- Windows: the shared mouse and keyboard work on the password screen after the lock screen is dismissed. The sign-in helper opened that screen without the access Windows requires for simulated input, so everything it sent was silently ignored. Failures there are now written to the log.

## [1.5.0] - 2026-10-28

### Added

- Windows: the install folder is added to the system PATH, so `mousex update`, `mousex status` and the other commands work in any new terminal. Installs that update to this version get it the next time MouseX starts; uninstalling removes it.
- The tray menu of the main computer shows the MouseX version of each connected computer next to its name. Computers on 1.4.0 or older show no version until they update.

## [1.4.0] - 2026-10-28

### Added

- Linux: MouseX is in the applications menu. Opening it starts MouseX if it is stopped and shows the status window; right-click it for **Restart** and, on the main computer, **Arrange screens**. The status window has a **Restart** button (**Start** while stopped).
- Windows clients: a LocalSystem service starts an input-only helper at boot, so an already-paired computer can receive keyboard and mouse input at the Windows login and lock screens. The normal user agent takes over after sign-in and forwards secure-desktop input through a local pipe restricted to SYSTEM and Administrators. The helper does not handle clipboard, files or UI. Ctrl+Alt+Del is not forwarded.

### Fixed

- Linux main computer: after the screen was locked the cursor could stop crossing until MouseX was restarted by hand. When libei or the capture ends, the agent now restarts by itself; behind the lock screen it waits for the unlock before asking again to allow the capture.
- A screen that reconnects with a new ID (flaky USB-C/HDMI cable, reboot) takes over its old place in the layout instead of being added again as a duplicate.

## [1.3.0] - 2026-10-27

### Added

- macOS as the main computer: `mousex install --role server` captures the keyboard, mouse and wheel with an event tap and sends them to the other computers, with the same hotkeys as Windows (Cmd+Option+Shift+1…9 jumps to a computer, F14 locks the cursor to the screen, Cmd+Option+Shift+Home brings the cursor back). The menu bar icon gets the main computer menu: computers, pause, lock the cursor, reconnect, log and About. Needs the **Accessibility** and **Input Monitoring** permissions. Media keys are not captured yet, and the screen editor is not bundled for macOS yet.
- Linux as the main computer, on Wayland: the agent places pointer barriers with the InputCapture portal on the screen edges that touch another computer, and while the cursor is on another computer it receives keys, motion, buttons and the wheel through libei. The other edges stay free, so a dock that hides at the bottom and the hot corners keep working; when the layout changes, the barriers move without asking for the permission again. Switch with `mousex install --role server`. Tested on GNOME 46 (Ubuntu 24.04), which asks to allow the capture every time MouseX starts. X11 sessions cannot be the main computer yet. Experimental.
- `mousex monitor` opens a live status window in the browser (`127.0.0.1:41416`): state, role, service, pointer, last input and the recent log. It is available on every platform.
- Linux main computer: `mousex side left|right [MACHINE]` puts the other computer on that side of your screens (new computers still start on the right), and `mousex arrange` opens a screen editor in the browser, with the same rules as **Arrange screens…** on Windows. The Linux screens keep the system's arrangement; you move the other computers' screens around them. The status window has the same side buttons and a link to the editor. Changes apply right away, without restarting the agent.
- Linux: an optional tray icon with the same menu as Windows, built with `--features tray` (needs the libdbus headers).
- Copying files: the computer that receives them shows "N files ready — paste with Ctrl+V" (Cmd+V on a Mac). A copy that takes longer than a second shows a progress window with the name, percentage and speed, and a **Cancel** button on Windows that stops the copy and deletes what had arrived. macOS shows the progress without Cancel; Linux shows only the notice.
- Windows: Print Screen opens the system screen capture, as on a Mac, when that option was never set on the computer.

### Fixed

- A screen taller than the one beside it no longer has a wall along the rest of its edge. Leaving it anywhere on that edge goes to the nearest point the two screens share, so the cursor cannot get stuck on the other computer.
- Failures while receiving files or writing the clipboard are written to the log; before, the copy could vanish without a trace.

### Security

- The status window (`127.0.0.1:41416`) only answers requests addressed to `127.0.0.1` or `localhost`, so a web page cannot read it through DNS rebinding.

## [1.2.0] - 2026-10-27

### Added

- Windows: the last item of the tray menu shows the installed version; clicking it opens **About MouseX** (version, author, license and project page).
- Arrange screens: the edges where two screens touch are highlighted on the canvas, which shows where the cursor crosses between them.
- Arrange screens: **Undo** and **Redo** with Ctrl+Z, Ctrl+Shift+Z and Ctrl+Y. A whole drag, a slider movement or a held arrow key counts as one step.
- Arrange screens: light and dark themes follow the system setting, and the fonts are bundled with the app (no requests to Google Fonts).
- Arrange screens: **Identify screens** shows a large number on every connected screen for 3 seconds, numbered left to right (ties broken top to bottom), on every computer (Windows, macOS and Linux X11; Wayland cannot position windows).
- Mac and Linux client: menu bar icon (macOS) or tray icon (Linux, via StatusNotifierItem) showing the connection status, **Open log** and the version with **About MouseX**.

### Fixed

- Print Screen on the main computer works on a Mac receiving the cursor: it opens the area capture (Cmd+Shift+4), and Shift+Print Screen opens the full-screen capture (Cmd+Shift+3). On Windows and Linux it is passed through as the normal Print Screen key.

## [1.1.6] - 2026-10-27

### Changed

- Automatic updates are checked every 30 minutes instead of once a day. A check is a single request to GitHub; the package is downloaded only when there is a new version.
- Windows: the MouseX agent re-creates the update task every time it starts, so the task follows the schedule of the installed version and comes back if it was deleted.

### Security

- Windows: the scheduled task definition is written to the MouseX folder in Program Files, which only administrators can change, instead of the user's temporary folder, where another program running as that user could swap it before it was registered.

## [1.1.5] - 2026-10-27

### Fixed

- After changing a screen's resolution the cursor could only reach part of it. A client screen that grows or shrinks now keeps touching its neighbors (it grows toward the free side). With no free side it grows to the left and pushes the screens on its left along, so the desk arrangement stays the same. If even that would move this computer's screens, that computer's screens are placed again instead of keeping the old size. Changes to this computer's own screens are noticed within 2 s.

## [1.1.4] - 2026-10-27

### Added

- **Arrange screens…**: a **Connected screens only** button removes ghost screens (computers or monitors that are no longer connected). They could push newly connected screens away from yours, so the cursor stopped crossing between computers and only the hotkeys worked.
- **Arrange screens…**: **Save** no longer closes the editor. The new layout applies at once, so you can test the cursor and keep adjusting.
- Linux as a client computer: keyboard, mouse, media keys, clipboard (text, images, files and folders), screen lock and automatic updates, installed with the same `install.sh` as macOS. X11 sessions use XTest; Wayland sessions use the desktop's remote control permission (RemoteDesktop portal with libei, GNOME 46 or KDE Plasma 6.1 or newer), which is experimental.
## [1.1.3] - 2026-10-22

### Added

- Windows: the agent restarts by itself if it crashes. The scheduled task now runs a small supervisor that keeps the real agent running (Task Scheduler only restarts tasks that fail to start, not ones that exit with an error).
- Windows: if Windows silently removes the keyboard and mouse hooks (it does that to hooks that respond too slowly), MouseX notices within a few seconds and installs them again.

## [1.1.2] - 2026-10-22

### Fixed

- Windows: after an automatic update the agent could exit with "address in use" (error 10048) because the previous one had not released its ports yet, leaving MouseX stopped until the next sign-in. The agent now waits up to 15 s for the ports.

## [1.1.1] - 2026-10-22

### Fixed

- macOS installer: no more `tmp: unbound variable` at the end, and the temporary folder is removed.
- macOS installer: asks for Accessibility only when the agent actually lacks it (updates keep the permission).

## [1.1.0] - 2026-10-22

### Added

- Automatic updates: every computer installs new releases by itself, once a day, only when they carry a valid Ed25519 signature (`SHA256SUMS.sig`). Failed updates roll back. Turn off with `"auto_update": false` in `config.json`; update now with `mousex update`. Installations of 1.0.0 need one manual update to get this.
- `mousex version` prints the version.
- Screens of the main computer can be dragged in **Arrange screens…**; on save, Windows is rearranged to match, so the arrangement no longer has to be repeated in Windows Settings.

### Fixed

- A client screen that disappears (cable swapped, monitor turned off) is no longer a cursor destination; it keeps its place in the layout for when it comes back.
- A client screen that changes resolution is resized in the layout, keeping its position and size on desk.

## [1.0.0] - 2026-10-22

First public release.

### Added

- **Shared desk:** move the cursor across screen edges between a Windows main
  computer and other Windows PCs or Macs, monitor by monitor, without any
  network address to type.
- **Arrange screens editor:** a visual editor to match the screen layout to
  your real desk, with a "size on desk" slider for physically larger or smaller
  screens. The main computer's screens always follow Windows' real arrangement.
- **Clipboard sync:** text, images (PNG, DIB, and TIFF), and files and folders
  (up to 2 GB), in both directions between Windows and Mac. Symbolic links are
  skipped.
- **Pairing:** each device has its own key pair. Pairing shows the same 6-digit
  code on both machines, which must be confirmed on both. Paired devices are
  remembered across reboots.
- **Encrypted transport:** QUIC with TLS 1.3. Mouse motion uses unreliable
  datagrams with sequence numbers, so the cursor never drifts; keys, clicks, and
  clipboard use reliable streams.
- **Automatic discovery:** mDNS, UDP broadcast, and a last-known address cache.
  No IP addresses to configure.
- **Automatic reconnection** with backoff, a 500 ms keepalive, and release of
  all held keys and buttons when a link drops.
- **Install once:** one command per Windows PC (`install.ps1`, or the
  `mousex.exe` download) and one command on macOS (`install.sh`). The Windows
  installer opens the firewall for the local subnet only. The macOS installer
  signs the binaries locally, so the Accessibility permission survives updates.
- **Tray icon** on Windows: machines numbered left to right with connection
  status, Pause sharing, Lock cursor to screen, Reconnect, Arrange screens, and
  Open log.
- **Hotkeys:** `Ctrl+Alt+Shift+1…9` to jump to a machine, `Scroll Lock` to lock
  the cursor to the current machine, and `Ctrl+Alt+Shift+Home` to bring the
  cursor home.
- **Keep the desk awake:** other machines stay awake while you are active on
  any of them. Locking the main PC (Win+L) locks the others too. Idle locks are
  not propagated.
- **Media keys** (play/pause, next, previous, volume, mute) work on the Mac.
- **Keyboards:** ABNT2 and international layouts through scan codes. Ctrl and
  Cmd are swapped when controlling a Mac. A one-time hint appears on a Mac whose
  keyboard layout does not match ABNT2.
- **Live monitor changes:** hot-plugging or rearranging monitors is detected on
  the server and on the clients.
- **Languages:** English and Portuguese, chosen from the operating system's
  language.
- **Security hardening:** pinned per-device certificates, pairing confirmation
  on both sides with memory of rejected devices, restricted-token reads for
  copied files, a private folder for received files, validation of device paths
  and Windows reserved names, and a Windows data folder writable only by
  Administrators.

[Unreleased]: https://github.com/actus7/mousex/compare/v1.7.0...HEAD
[1.7.0]: https://github.com/actus7/mousex/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/actus7/mousex/compare/v1.5.9...v1.6.0
[1.5.9]: https://github.com/actus7/mousex/compare/v1.5.8...v1.5.9
[1.5.8]: https://github.com/actus7/mousex/compare/v1.5.7...v1.5.8
[1.5.7]: https://github.com/actus7/mousex/compare/v1.5.6...v1.5.7
[1.5.6]: https://github.com/actus7/mousex/compare/v1.5.5...v1.5.6
[1.5.5]: https://github.com/actus7/mousex/compare/v1.5.4...v1.5.5
[1.5.4]: https://github.com/actus7/mousex/compare/v1.5.3...v1.5.4
[1.5.3]: https://github.com/actus7/mousex/compare/v1.5.2...v1.5.3
[1.5.2]: https://github.com/actus7/mousex/compare/v1.5.1...v1.5.2
[1.5.1]: https://github.com/actus7/mousex/compare/v1.5.0...v1.5.1
[1.5.0]: https://github.com/actus7/mousex/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/actus7/mousex/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/actus7/mousex/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/actus7/mousex/compare/v1.1.6...v1.2.0
[1.1.6]: https://github.com/actus7/mousex/compare/v1.1.5...v1.1.6
[1.1.5]: https://github.com/actus7/mousex/compare/v1.1.4...v1.1.5
[1.1.4]: https://github.com/actus7/mousex/compare/v1.1.3...v1.1.4
[1.1.3]: https://github.com/actus7/mousex/compare/v1.1.2...v1.1.3
[1.1.2]: https://github.com/actus7/mousex/compare/v1.1.1...v1.1.2
[1.1.1]: https://github.com/actus7/mousex/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/actus7/mousex/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/actus7/mousex/releases/tag/v1.0.0
