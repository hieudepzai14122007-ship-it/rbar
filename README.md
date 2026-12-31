# rbar

A lightweight top bar for Windows 11, written in Rust on plain Win32. One layered window drawn in
software, no web view and no runtime: the release build is a single ~550 KB exe.

![rbar on a 1920 px wide screen (mockup)](docs/bar.png)

| Left island | Right island |
| --- | --- |
| ![Launcher, workspaces and taskbar (mockup)](docs/bar-left.png) | ![Media, language, tray, wallpaper, quota, network, battery, volume, clock and control centre (mockup)](docs/bar-right.png) |

<sub>**Mockup, not a screenshot.** It is drawn from rbar's own layout code (bar height, island
shape, paddings, colours and the default plugin order) at 200% scaling. Inter and Microsoft's
Fluent System Icons stand in for Segoe UI Variable and Segoe Fluent Icons, the taskbar icons are
placeholders, and the song is made up.</sub>

Everything on the bar is a **plugin**. Pick which plugins sit on the left and right islands, and in
what order, by dragging them around in the settings window.

![Settings: layout tab](docs/settings-layout.png)

## Install

Download **`rbar-setup-<version>.exe`** from the
[latest release](https://github.com/hieudepzai14122007-ship-it/rbar/releases/latest) and run it.
It needs Windows 11, but not admin rights: it installs for your account only, adds rbar to the
Start menu, and can start it when you sign in. Run a newer setup to update. To remove rbar, use
*Settings → Apps → Installed apps*.

The release also has the bare `rbar.exe`, if you'd rather not install anything: put it anywhere and
run it, and turn on *Start with Windows* in the settings' General tab if you want.

Neither is code-signed, so Windows may say *Windows protected your PC*. Click **More info**, then
**Run anyway**. Some antivirus tools may also flag rbar, because it registers hotkeys, starts with
Windows and reads other apps' windows (for the taskbar). To check it yourself, build it from source
(see [Build](#build)).

## Plugins

| Plugin | On the bar | Click |
|---|---|---|
| Launcher | Search icon | The apps you used last, every app by name, and search as you type (also <kbd>Alt</kbd>+<kbd>Space</kbd>); middle click opens Windows search |
| Workspaces | One dot per [komorebi](https://github.com/LGUG2Z/komorebi) workspace, or per Windows virtual desktop when komorebi isn't running | Switch to it; wheel moves to the previous / next one |
| Taskbar | One icon per running app | Activate, cycle its windows, or minimise |
| Sys stats | CPU, RAM, network speed | |
| Now playing | Title and artist of what's playing in any app | Play / pause; wheel skips tracks; middle click moves to the next app playing |
| Keyboard | `VI` / `EN`: [UniKey](https://www.unikey.org)'s mode while it runs, else the focused window's keyboard layout | Flips UniKey's mode, or Win+Space |
| Tray | Arrow that opens the tray icons | The apps' own tray menus |
| Wallpaper | Picture icon | Wallpaper gallery (also <kbd>Alt</kbd>+<kbd>E</kbd>), with [live wallpapers](#live-wallpapers) in it; right click picks a random picture |
| Claude quota | 5-hour and 7-day usage pies | Shows reset times; right click refreshes |
| Network | Wi-Fi with its signal bars, Ethernet, or offline; a warning icon when there's no internet. Optionally the network name | Wi-Fi panel: join, leave, switch off; middle click flips the name |
| Battery | Level and charging state | Shows time remaining |
| Volume | Speaker icon | Volume panel with per-app sliders; right click mutes, wheel changes volume |
| Clock | Time, optionally the date | Opens the notification center; middle click flips the date |
| Control center | `...` | Quick toggles, Wi-Fi and Bluetooth panels, volume / mic / brightness sliders, power plan, media controls |
| Scripts | The first line a command of yours prints | Runs your click command, or the script again |

## Settings

Open the settings window from the bar's right-click menu, rbar's tray icon, or with
`rbar --settings` while the bar is running.

- **Layout**: three zones, *Left island*, *Right island* and *Available* (not on the bar). Drag a
  chip to reorder it, move it to the other island, or drop it on Available to hide it. Esc cancels
  a drag. Click a chip to see that plugin's options.
- **Options**: clock format and date, the network name, the wallpaper folder and gallery hotkey,
  the search hotkey, the quota script. Hotkeys are recorded: click the box and press the new combination.
- **General**: accent colour, start with Windows, auto-hide (the bar slides away until the mouse
  rests at the top of the screen, and windows get its space), the settings file, reset everything.

![Dragging a plugin](docs/settings-drag.png)

Every change is saved at once to `%APPDATA%\rbar\settings.json`, which you can also edit by hand;
the bar picks up the change within two seconds. If the file has an error, the bar keeps its last
good settings and the settings window says so; a change made there in the meantime first keeps
your version as `settings.json.broken`. Missing keys take their defaults, so the file only needs
what you want to change:

```json
{
  "left": ["launcher", "workspaces", "taskbar"],
  "right": ["stats", "media", "lang", "tray", "wallpaper", "quota", "network", "battery", "volume", "clock", "control"],
  "accent": "#4cc2ff",
  "autohide": false,
  "plugins": {
    "launcher":  { "hotkey": "Alt+Space" },
    "wallpaper": { "dir": "C:\\Users\\you\\Pictures\\Wallpapers", "hotkey": "Alt+E" },
    "quota":     { "script": "C:\\Tools\\rbar\\claude-quota.ps1" },
    "clock":     { "h24": true, "date": false },
    "network":   { "name": false }
  }
}
```

### Live wallpapers

With [frame-rust](https://github.com/aliumutidiz/frame-rust) installed, the gallery also shows its live
wallpapers, before the pictures. Double-click one to play it on every display; pick a picture to stop
it. To add one, import it in frame-rust, or put its folder (the one with `project.json`) in the
wallpaper folder. frame-rust restarts at each change, in the tray.

### Script plugins

Any command can be a plugin. Add it under `plugins.scripts`, then drag `script:<name>` onto an
island (it waits in *Available*). rbar runs `cmd` through `cmd.exe` every `every` seconds (default
60) and shows the first non-empty line it prints; nothing printed hides the plugin. A left click runs
`click`, or runs `cmd` again when there is no `click`.

```json
"scripts": {
  "weather": { "cmd": "curl -s wttr.in/Hanoi?format=%t", "every": 900, "click": "start https://wttr.in/Hanoi" },
  "ip":      { "cmd": "powershell -NoProfile -Command (irm ifconfig.me)", "every": 3600 }
}
```

Output is read as UTF-8: for accented text from a console tool, start the command with `chcp 65001>nul &`.

Hotkeys are written like `Alt+E`, `Ctrl+Shift+F5` or `Win+Space`; an empty string turns one off.

![Settings: general tab](docs/settings-general.png)

## Build

Needs Rust (stable, MSVC toolchain) on Windows 11.

```powershell
cargo build --release
cargo test
```

The exe is `target\release\rbar.exe`. Run it once and it docks at the top of the primary screen;
running it again while it's up does nothing (or opens settings with `--settings`). To start it
with Windows, turn on *Start with Windows* in the General tab.

The installer is an [Inno Setup](https://jrsoftware.org/isinfo.php) script. With Inno Setup 6.3
or later, `iscc /DAppVersion=0.1.0 installer\rbar.iss` turns the release build into
`dist\rbar-setup-0.1.0.exe`.

GitHub Actions ([build.yml](.github/workflows/build.yml)) builds rbar, runs the tests and makes
the installer on every push to `main` and every pull request. Each run keeps the files as a download
for a while. To ship a version, set `version` in `Cargo.toml`, then push a matching tag
(`git tag v0.1.0 && git push origin v0.1.0`): that run publishes the release.

## Notes

- The Claude quota plugin is optional and starts in *Available*. It shows your Claude plan's usage
  from `%TEMP%\claude-quota.json`, which a PowerShell script (the `quota.script` setting) refreshes
  once a minute. Use [`extras/claude-quota.ps1`](extras/claude-quota.ps1) (also attached to each
  release): it needs [Claude Code](https://claude.com/claude-code) logged in and calls the same
  unofficial usage endpoint as Claude Code's `/usage`, so it may stop working without notice.
- Workspaces follow komorebi while it runs (rbar subscribes to it over a named pipe) and Windows'
  virtual desktops otherwise. Windows has no public API to switch desktops, so rbar presses
  <kbd>Ctrl</kbd>+<kbd>Win</kbd>+<kbd>←</kbd>/<kbd>→</kbd> for you.
- On Windows 11 24H2 and later, Windows only tells apps the Wi-Fi name when they may use your
  location (Settings > Privacy & security > Location, *Let desktop apps access your location*).
  Without it the Network plugin still shows Wi-Fi, and shows "Wi-Fi" for the name. Windows counts
  that query as a location read (rbar may appear under recent location activity), so rbar asks at
  most every 30 seconds, and only every 10 minutes once Windows refuses.
- The Wi-Fi panel needs the same access to list nearby networks. Without it, it shows the ones you
  have saved. A password you type goes to Windows, which keeps it in the network's profile; rbar
  stores nothing. Hidden networks and company sign-ins are left to Windows' settings.
- The Bluetooth panel connects and disconnects headphones and speakers, and pairs new devices. Mice,
  keyboards and controllers connect by themselves when you switch them on. To remove a device, use
  *More Bluetooth settings*.
- rbar draws itself at the display scaling of the primary screen as it was when rbar started, so
  it is sharp at 125%, 150% and so on. After changing the scaling, restart rbar (some Windows versions
  need a sign-out first); until then Windows stretches it and it looks blurry. Popups opened on another screen with a different scaling are
  stretched by Windows too (the bar itself is always on the primary screen).
- The folder and file pickers in settings run as a short-lived `rbar --pick` process, so the
  shell's dialog libraries never load into the bar itself.
- App names and icons come from a cache in `%LOCALAPPDATA%\rbar\apps\`, which a short-lived
  `rbar --apps` process rebuilds from the Start Menu and `shell:AppsFolder` at startup and when the
  launcher opens with a cache over 10 minutes old. The very first build takes up to half a minute;
  until then the launcher shows plain squares for icons.
- For its Recent row the launcher notes which app comes to the front, however it was opened, in
  `%LOCALAPPDATA%\rbar-recent.json`: app names and times only, and only on this PC. Delete the file
  while rbar is closed to clear it. Programs without a Start Menu entry don't show up.

## License

[MIT](LICENSE)
