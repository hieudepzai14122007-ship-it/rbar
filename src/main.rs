//! rbar: a native replacement for the YASB bar in ~/.config/yasb (no lyrics).
//! One layered Win32 window, software-drawn. Layout numbers were measured from the YASB bar.
#![windows_subsystem = "windows"]

use serde::{de::IgnoredAny, Deserialize};
use std::{
    cell::RefCell,
    ffi::c_void,
    io::{BufRead, BufReader},
    mem::{size_of, zeroed, ManuallyDrop},
    os::windows::{io::FromRawHandle, process::CommandExt},
    process::Command,
    collections::BTreeMap,
    sync::{atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed}, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Globalization::LCIDToLocaleName,
        Graphics::{Dwm::*, Gdi::*},
        Media::Audio::{Endpoints::IAudioEndpointVolume, *},
        Storage::FileSystem::*,
        System::{
            Com::*, DataExchange::COPYDATASTRUCT, LibraryLoader::GetModuleHandleW, Pipes::*, Power::*,
            Registry::*, SystemInformation::GetLocalTime, Threading::*,
        },
        UI::{Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

// ---- look (paths, hotkeys, accent and the plugin layout are in settings.json) ----
const H: i32 = 36; // bar height
const RAIL: i32 = 4; // strip joining the two islands
const R: f32 = 16.0; // island corner radius
const FG: u32 = 0xffffff;
const ICON: u32 = 0xe6e6e6;
const MUTED: u32 = 0x868686;
const PILL: u32 = 0x262626; // white at 15% over black
const WS_IDLE: u32 = 0x3d3d3d;

// ---- display scaling
// rbar is system-DPI aware (rbar.manifest): Windows stops stretching it and hands it physical
// pixels everywhere (screen and monitor sizes, cursor, mouse messages, appbar rects). Every size in
// the code stays a logical number measured at 100%; the drawing primitives (Canvas::pill / boxed /
// line / draw_icon, text, label, cc::label_fit) scale them on the way out, and window procs turn
// mouse positions back into logical ones with `lg`. Code that works on Canvas::px directly, and
// window positions on screen, are physical.
// ponytail: one scale for the whole process, read once at startup. Changing the display scaling
// needs an rbar restart (Windows stretches it until then), and popups opened on a monitor with
// another scaling are stretched by Windows. The bar is on the primary monitor, so it's always sharp.
static SCALE: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0f32: tests never run startup, so they see 100%
fn scale() -> f32 { f32::from_bits(SCALE.load(Relaxed)) }
fn init_scale() {
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() };
    SCALE.store((dpi.max(96) as f32 / 96.0).to_bits(), Relaxed);
}
/// Logical pixels to physical at scale `s`, rounding halves up. Every edge goes through here, so two
/// things that touch at 100% still touch at any scale (no seams at 125% / 175%).
fn px_at(v: i32, s: f32) -> i32 { (v as f32 * s + 0.5).floor() as i32 }
/// The logical pixel whose physical cell holds physical pixel `p`: px(lg(p)) <= p < px(lg(p) + 1),
/// so hit tests in logical units agree with what was drawn.
fn lg_at(p: i32, s: f32) -> i32 {
    let mut v = ((p as f32 + 0.5) / s).floor() as i32; // right, or off by one at a float tie
    while px_at(v, s) > p { v -= 1 }
    while px_at(v + 1, s) <= p { v += 1 }
    v
}
fn px(v: i32) -> i32 { px_at(v, scale()) }
fn lg(p: i32) -> i32 { lg_at(p, scale()) }
/// A lparam's client (x, y), physical, as logical pixels.
fn lg_xy(lp: LPARAM) -> (i32, i32) { (lg((lp.0 & 0xffff) as i16 as i32), lg((lp.0 >> 16 & 0xffff) as i16 as i32)) }

// font slots
const F_TEXT: usize = 0;
const F_ICON: usize = 1;
const F_SMALL: usize = 2;
const F_NERD: usize = 3;
const F_ICON14: usize = 4;
const F_TEXT13: usize = 5;
const F_TEXT11: usize = 6;
const F_SEARCH: usize = 7;
const F_TILE: usize = 8;
const F_LIST: usize = 9;
static FONTS: std::sync::OnceLock<[usize; 10]> = std::sync::OnceLock::new();
fn font(i: usize) -> HFONT { HFONT(FONTS.get().map_or(0, |f| f[i]) as *mut c_void) }

const WM_APPBAR: u32 = WM_APP + 1;
const WM_KOMOREBI: u32 = WM_APP + 2;
const WM_OPEN_SETTINGS: u32 = WM_APP + 4;
const WM_SCRIPT_DONE: u32 = WM_APP + 6;
const WM_MOUSELEAVE: u32 = 0x02A3;
const NO_WINDOW: u32 = 0x0800_0000; // CREATE_NO_WINDOW
static SHELLHOOK: AtomicU32 = AtomicU32::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static KOMOREBI_UP: AtomicBool = AtomicBool::new(false);
static KOMOREBI_MON: AtomicU32 = AtomicU32::new(0); // komorebi's index for the monitor whose workspaces the dots show

mod apps;
mod cc;
mod live;
mod media;
mod net;
mod prefs;
mod radio;
mod search;
mod settings;
mod vol;
mod wall;
use settings::cfg;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind { Launch, Ws(usize), Task(usize), Stats, Media, Lang, Tray, Wall, Quota, Network, Battery, Volume, Clock, Control, Script(usize) }
#[derive(Clone, Copy)]
enum Btn { Left, Middle, Right, WheelUp, WheelDown }

struct Task { key: String, wins: Vec<HWND>, icon: HICON, icon_from: HWND } // icon_from: the window lending the icon, null for ours (the exe's, a Store app's cached one)
struct Item { x0: i32, x1: i32, kind: Kind }
struct Part { font: usize, text: String, color: u32, gap: i32 }
/// As a part's gap: the next part is drawn on top of this one (layered icon glyphs).
const OVER: i32 = i32::MIN;
struct Seg { kind: Kind, pad: i32, parts: Vec<Part> }

struct St {
    hwnd: HWND,
    x: i32,
    y: i32,
    w: i32,
    tasks: Vec<Task>,
    fg: HWND,
    ws: (usize, usize), // (count, focused) from komorebi while it runs, else Windows virtual desktops
    items: Vec<Item>,
    hover: Option<Kind>,
    quota: Option<Quota>,
    quota_seen: Option<SystemTime>, // write time of the quota file we last read
    quota_alt: bool,
    bat_alt: bool,
    clock_alt: bool,
    net_alt: bool, // middle click flips the network name
    muted: bool,
    vol: Option<IAudioEndpointVolume>,
    stats: Option<Stats>, // CPU / RAM / network readout, while the "stats" plugin is on the bar
    media: Option<media::Now>, // what's playing, while the "media" plugin is on the bar
    net: Option<net::Net>, // how we're connected, while the "network" plugin is on the bar
    ticks: u32,
    sig: String,
    auto: bool, // auto-hide is on
    out: bool, // the bar is out, or on its way
    rows: i32, // how much of it shows, in physical pixels: 0 hidden, px(H) all
    over: bool, // the mouse is on it (hidden: at the top edge)
    since: Instant, // when `over` last changed
    full: bool, // a fullscreen app is in front
}

thread_local!(static ST: RefCell<Option<St>> = const { RefCell::new(None) });

/// Run `f` on the bar state. Re-entrant calls (a sent message arriving while we are
/// already inside one) are dropped instead of panicking.
fn with<T>(f: impl FnOnce(&mut St) -> T) -> Option<T> {
    ST.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
fn cref(rgb: u32) -> COLORREF { COLORREF((rgb & 0xff) << 16 | rgb & 0xff00 | rgb >> 16) }
fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }
fn part(font: usize, text: impl Into<String>, color: u32, gap: i32) -> Part {
    Part { font, text: text.into(), color, gap }
}

// ---------------------------------------------------------------- script plugins

/// A script plugin's last output, and when its current or last run started.
struct Run { text: String, started: Option<Instant>, busy: bool }
static RUNS: Mutex<BTreeMap<String, Run>> = Mutex::new(BTreeMap::new());
fn runs() -> std::sync::MutexGuard<'static, BTreeMap<String, Run>> { RUNS.lock().unwrap_or_else(|e| e.into_inner()) }

/// `cmd` through cmd.exe, as typed (/S strips just the outer quotes we add), with no console window.
fn sh(cmd: &str) -> Command {
    let mut c = Command::new("cmd.exe");
    c.raw_arg(format!("/S /C \"{cmd}\"")).creation_flags(NO_WINDOW);
    c
}

/// `s` cut to `n` characters, the last one an ellipsis when it was longer.
fn fit(s: &str, n: usize) -> String {
    if s.chars().count() > n { s.chars().take(n - 1).chain(Some('\u{2026}')).collect() } else { s.into() }
}

/// The first non-empty line a script printed, cut to fit the bar.
// ponytail: decoded as UTF-8; console apps that print in the OEM code page lose accents (chcp 65001 fixes it)
fn first_line(out: &[u8]) -> String {
    let text = String::from_utf8_lossy(out);
    fit(text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(""), 60)
}

/// Start each script on the bar whose interval is up, one run at a time each. A finished run
/// posts WM_SCRIPT_DONE to the bar (`bar`, an HWND as isize) so the new text shows at once.
// ponytail: no timeout, a script that hangs just never updates; kill it after N s if that bites
fn run_due_scripts(bar: isize) {
    let s = cfg();
    let mut all = runs();
    for name in s.left.iter().chain(&s.right).filter_map(|id| id.strip_prefix("script:")) {
        let Some(sc) = s.plugins.scripts.get(name) else { continue };
        let r = all.entry(name.into()).or_insert(Run { text: String::new(), started: None, busy: false });
        if r.busy || r.started.is_some_and(|t| t.elapsed().as_secs() < sc.every.max(1)) { continue }
        (r.busy, r.started) = (true, Some(Instant::now()));
        let (name, cmd) = (name.to_string(), sc.cmd.clone());
        std::thread::spawn(move || {
            let text = sh(&cmd).output().map_or_else(|e| format!("error: {e}"), |o| first_line(&o.stdout));
            if let Some(r) = runs().get_mut(&name) { (r.text, r.busy) = (text, false) }
            unsafe { let _ = PostMessageW(Some(HWND(bar as *mut c_void)), WM_SCRIPT_DONE, WPARAM(0), LPARAM(0)); }
        });
    }
}

fn script_seg(name: &str) -> Option<Seg> {
    let i = cfg().plugins.scripts.keys().position(|k| k == name)?;
    let text = runs().get(name).map(|r| r.text.clone()).filter(|t| !t.is_empty())?;
    Some(Seg { kind: Kind::Script(i), pad: 10, parts: vec![part(F_TEXT, text, FG, 0)] })
}

/// Left click on script plugin `i`: run its `click` command, or run the script again now if it has none.
fn click_script(i: usize, bar: isize) {
    let Some((name, click)) = cfg().plugins.scripts.iter().nth(i).map(|(n, s)| (n.clone(), s.click.clone())) else { return };
    if click.is_empty() {
        if let Some(r) = runs().get_mut(&name) { r.started = None }
        run_due_scripts(bar);
    } else {
        let _ = sh(&click).spawn();
    }
}

// ---------------------------------------------------------------- now playing

/// A note (accent while playing) and "Title - Artist"; nothing when no app has a media session.
fn media_seg(st: &St) -> Option<Seg> {
    let n = st.media.as_ref()?;
    let text = if n.artist == "Unknown Artist" { n.title.clone() } else { format!("{} \u{2013} {}", n.title, n.artist) };
    let (glyph, color) = if n.playing { (cfg().accent(), FG) } else { (MUTED, MUTED) };
    Some(Seg { kind: Kind::Media, pad: 10, parts: vec![part(F_ICON, '\u{EC4F}', glyph, 8), part(F_TEXT, fit(&text, 45), color, 0)] })
}

// ---------------------------------------------------------------- keyboard / UniKey

// UniKey's tray icon, learned from its tray messages: its window (0 until seen) and whether
// Vietnamese mode is on. Its tooltip reads "Click to turn off Vietnamese mode" while it is.
static UNIKEY: AtomicIsize = AtomicIsize::new(0);
static UNIKEY_VI: AtomicBool = AtomicBool::new(false);

/// Some(true / false) for a UniKey tray tooltip in Vietnamese / English mode, None for any other icon.
fn unikey_mode(tip: &str) -> Option<bool> { tip.contains("Vietnamese mode").then(|| tip.contains("turn off")) }

/// "VI" / "EN" from UniKey while it runs, else the language of the focused window's keyboard layout.
unsafe fn lang_seg(st: &St) -> Option<Seg> {
    let uk = HWND(UNIKEY.load(Relaxed) as *mut c_void);
    let (code, on) = if !uk.is_invalid() && IsWindow(Some(uk)).as_bool() {
        let vi = UNIKEY_VI.load(Relaxed);
        ((if vi { "VI" } else { "EN" }).to_string(), vi)
    } else {
        let hkl = GetKeyboardLayout(GetWindowThreadProcessId(st.fg, None));
        let mut buf = [0u16; 85];
        let n = LCIDToLocaleName(hkl.0 as u32 & 0xffff, Some(&mut buf), 0);
        let name = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
        (name.split('-').next().unwrap_or("").to_uppercase(), false)
    };
    if code.is_empty() { return None }
    Some(Seg { kind: Kind::Lang, pad: 9, parts: vec![part(F_TEXT, code, if on { cfg().accent() } else { FG }, 0)] })
}

/// Left click on the keyboard plugin: click UniKey's tray icon (which flips V / E), or Win+Space.
unsafe fn switch_lang() {
    let uk = HWND(UNIKEY.load(Relaxed) as *mut c_void);
    let icon = if uk.is_invalid() { None } else { tray(|t| t.shown().position(|i| i.hwnd == uk)).flatten() };
    match icon {
        Some(i) => {
            tray_click(i, WM_LBUTTONDOWN);
            tray_click(i, WM_LBUTTONUP);
        }
        None => combo(&[VK_LWIN, VK_SPACE]),
    }
}

// ---------------------------------------------------------------- claude quota

#[derive(Deserialize)]
struct Quota { updated: i64, rate_limits: Limits }
#[derive(Deserialize)]
struct Limits { five_hour: Option<Window>, seven_day: Option<Window> }
#[derive(Deserialize)]
struct Window { used_percentage: f64, resets_at: i64 }

fn quota_file() -> std::path::PathBuf { std::env::temp_dir().join("claude-quota.json") }

fn load_quota() -> Option<Quota> {
    serde_json::from_str(&std::fs::read_to_string(quota_file()).ok()?).ok()
}

/// Run fetch-usage.ps1, which asks Claude's servers for current usage and rewrites the quota file
/// (it skips the call if the file is under 15 s old, and handles login renewal).
// ponytail: a short-lived PowerShell once a minute (~0.3 s CPU) instead of an HTTPS client in the
// bar; move the request in-process (WinHTTP) if that shows up.
fn fetch_quota() {
    let script = cfg().plugins.quota.script.clone();
    if script.is_empty() { return }
    let _ = Command::new("powershell.exe").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script, "-Detached"]).creation_flags(NO_WINDOW).spawn();
}

fn remaining(secs: i64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d >= 1 { format!("{d}d {h}h") } else if h >= 1 { format!("{h}h {m}m") } else { format!("{}m", m.max(1)) }
}

/// (used %, label, time to reset). A window whose reset time has passed starts over at 0%.
fn window(w: &Option<Window>, now: i64) -> (f64, String, String) {
    match w {
        Some(w) if w.resets_at > now => (w.used_percentage, format!("{:.0}%", w.used_percentage), remaining(w.resets_at - now)),
        _ => (0.0, "0%".into(), "-".into()),
    }
}

/// Pie glyph and colour for a usage percentage: nf-md-circle_outline, then circle_slice_1..8,
/// green / yellow from 50% / red from 80% (as yasb-claude-quota.ps1 did for the 5-hour limit).
fn ring(pct: f64) -> (char, u32) {
    let step = (pct.clamp(0.0, 100.0) / 12.5).ceil() as u32;
    let glyph = if step == 0 { '\u{F0766}' } else { char::from_u32(0xF0A9D + step).unwrap_or('?') };
    (glyph, if pct >= 80.0 { 0xef4747 } else if pct >= 50.0 { 0xf9c74f } else { 0x4ade80 })
}

/// One limit as shown on the bar: pie glyph, colour, "29%", time until it resets.
struct Limit { glyph: char, color: u32, text: String, reset: String }

/// The 5-hour and 7-day limits and how old the numbers are. None when there is no data yet.
fn quota_view(q: Option<&Quota>, now: i64) -> Option<(Limit, Limit, String)> {
    let q = q?;
    let limit = |w: &Option<Window>| {
        let (pct, text, reset) = window(w, now);
        let (glyph, color) = ring(pct);
        Limit { glyph, color, text, reset }
    };
    let age = now - q.updated;
    let updated = if age < 60 { "just now".into() } else { format!("{} ago", remaining(age)) };
    Some((limit(&q.rate_limits.five_hour), limit(&q.rate_limits.seven_day), updated))
}

// ---------------------------------------------------------------- komorebi

#[derive(Deserialize)]
struct Notification { state: KState }
#[derive(Deserialize)]
struct KState { monitors: Ring<Monitor> }
#[derive(Deserialize)]
struct Ring<T> { elements: Vec<T>, focused: usize }
#[derive(Deserialize)]
struct Monitor { size: KRect, workspaces: Ring<IgnoredAny> }
#[derive(Deserialize)]
struct KRect { left: i32, top: i32 }

/// (workspace count, focused index, komorebi's monitor index) of the primary monitor from one notification line.
fn parse_ws(line: &str) -> Option<(usize, usize, usize)> {
    let n: Notification = serde_json::from_str(line).ok()?;
    let mons = n.state.monitors.elements;
    let i = mons.iter().position(|m| m.size.left == 0 && m.size.top == 0).unwrap_or(0);
    let m = mons.get(i)?;
    Some((m.workspaces.elements.len(), m.workspaces.focused, i))
}

/// Focus workspace `ws` on the bar's monitor (plain focus-workspace would act on the focused monitor).
fn komorebi_focus(ws: usize) {
    komorebic(&["focus-monitor-workspace", &KOMOREBI_MON.load(Relaxed).to_string(), &ws.to_string()]);
}

fn komorebic(args: &[&str]) {
    let _ = Command::new("komorebic").args(args).creation_flags(NO_WINDOW).spawn();
}

/// komorebi pushes its state down a named pipe we own; forward workspace changes to the bar.
fn komorebi_thread(hwnd: isize) {
    let post = move |count: usize, focused: usize| unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_KOMOREBI, WPARAM(count), LPARAM(focused as isize));
    };
    let pipe = unsafe {
        CreateNamedPipeW(w!(r"\\.\pipe\rbar"), PIPE_ACCESS_INBOUND, PIPE_TYPE_BYTE | PIPE_WAIT, 1, 0, 1 << 20, 0, None)
    };
    if pipe.is_invalid() { return }
    // Ask komorebi to connect, retrying every 15s until it does. Its socket file only exists
    // while it runs, which saves spawning komorebic (~100 ms of CPU) when it is not.
    let sock = std::env::var("LOCALAPPDATA").unwrap_or_default() + r"\komorebi\komorebi.sock";
    std::thread::spawn(move || loop {
        if !KOMOREBI_UP.load(Relaxed) && std::path::Path::new(&sock).exists() {
            let _ = Command::new("komorebic").args(["subscribe-pipe", "rbar"]).creation_flags(NO_WINDOW).status();
        }
        std::thread::sleep(Duration::from_secs(15));
    });
    let file = ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(pipe.0) });
    loop {
        unsafe { let _ = ConnectNamedPipe(pipe, None); }
        KOMOREBI_UP.store(true, Relaxed);
        for line in BufReader::new(&*file).lines() {
            let Ok(line) = line else { break };
            if let Some((count, focused, mon)) = parse_ws(&line) {
                KOMOREBI_MON.store(mon as u32, Relaxed);
                post(count, focused);
            }
        }
        KOMOREBI_UP.store(false, Relaxed);
        unsafe { let _ = DisconnectNamedPipe(pipe); }
        let (count, focused) = win_desktops(); // back to Windows' desktops
        post(count, focused);
    }
}

// ---------------------------------------------------------------- Windows virtual desktops

const VDESKTOPS: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops");

/// A binary value under VDESKTOPS; empty if missing.
fn reg_bin(name: PCWSTR) -> Vec<u8> {
    let mut buf = vec![0u8; 16 * 64];
    let mut n = buf.len() as u32;
    let ok = unsafe { RegGetValueW(HKEY_CURRENT_USER, VDESKTOPS, name, RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut n)) };
    buf.truncate(if ok == ERROR_SUCCESS { n as usize } else { 0 });
    buf
}

/// (count, current index) from Explorer's list of desktop GUIDs (16 bytes each) and the current one.
fn desktop_index(ids: &[u8], cur: &[u8]) -> (usize, usize) {
    match ids.len() / 16 {
        0 => (1, 0), // no list until a second desktop is ever made
        n => (n, ids.chunks(16).position(|id| id == cur).unwrap_or(0)),
    }
}
fn win_desktops() -> (usize, usize) { desktop_index(&reg_bin(w!("VirtualDesktopIDs")), &reg_bin(w!("CurrentVirtualDesktop"))) }

/// Post Windows' desktops to the bar whenever they change, unless komorebi owns the dots.
// ponytail: polls (two registry reads, 4 times a second); Explorer writes these values without
// raising registry change notifications, so RegNotifyChangeKeyValue never wakes up.
fn desktops_thread(hwnd: isize) {
    let mut last = None;
    loop {
        let now = (!KOMOREBI_UP.load(Relaxed)).then(win_desktops);
        if let Some((count, focused)) = now.filter(|_| now != last) {
            unsafe { let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_KOMOREBI, WPARAM(count), LPARAM(focused as isize)); }
        }
        last = now;
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Move `steps` desktops right (negative: left) with Ctrl+Win+arrow.
// ponytail: Windows has no public API to switch desktops (the COM one changes every build),
// so this types the shortcut; one press per step.
unsafe fn shift_desktop(steps: isize) {
    let arrow = if steps < 0 { VK_LEFT } else { VK_RIGHT };
    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..zeroed() } },
    };
    let mut inputs = vec![key(VK_LCONTROL, false), key(VK_LWIN, false)];
    for _ in 0..steps.unsigned_abs() { inputs.extend([key(arrow, false), key(arrow, true)]) }
    inputs.extend([key(VK_LWIN, true), key(VK_LCONTROL, true)]);
    SendInput(&inputs, size_of::<INPUT>() as i32);
}

// ---------------------------------------------------------------- taskbar

unsafe extern "system" fn enum_cb(h: HWND, lp: LPARAM) -> BOOL {
    let out = &mut *(lp.0 as *mut Vec<HWND>);
    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let app = ex & WS_EX_APPWINDOW.0 != 0;
    // cheapest checks first: this runs for every top-level window, every 2 seconds
    if !IsWindowVisible(h).as_bool() || ex & WS_EX_TOOLWINDOW.0 != 0 || GetWindowTextLengthW(h) == 0 {
        return true.into();
    }
    let owned = GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid());
    let mut cloaked = 0u32; // set for windows on other workspaces or desktops, and suspended UWP apps
    let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
    let mut cls = [0u16; 64];
    let n = GetClassNameW(h, &mut cls) as usize;
    if cloaked == 0
        && (app || (!owned && ex & WS_EX_NOACTIVATE.0 == 0))
        && String::from_utf16_lossy(&cls[..n]) != "Windows.UI.Core.CoreWindow"
    {
        out.push(h);
    }
    true.into()
}

unsafe fn exe_of(h: HWND) -> String {
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
        let mut buf = [0u16; 512];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(p);
        if ok { return String::from_utf16_lossy(&buf[..n as usize]) }
    }
    format!("pid:{pid}")
}

/// An icon's width in pixels (0 if it can't be read).
unsafe fn icon_width(i: HICON) -> i32 {
    let mut ii = ICONINFO::default();
    if GetIconInfo(i, &mut ii).is_err() { return 0 }
    let mut bm = BITMAP::default();
    GetObjectW(ii.hbmMask.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut c_void));
    if !ii.hbmColor.is_invalid() { let _ = DeleteObject(ii.hbmColor.into()); }
    let _ = DeleteObject(ii.hbmMask.into());
    bm.bmWidth
}

/// The icon for window `h` and the window it belongs to (null when it is our own copy of the exe's).
unsafe fn icon_of(h: HWND, exe: &str) -> (HICON, HWND) {
    // At 100% the first icon there is, small ones first. Above, the smallest the window has that is
    // at least the size drawn: an app's own 24 px icon at 150%, else a 32 px one shrunk beats a 16 px one blown up.
    let want = px(16);
    let take = |best: &mut Option<(i32, HICON)>, i: HICON| -> bool { // true: look no further
        if want == 16 { *best = Some((16, i)); return true }
        let w = icon_width(i);
        if best.is_none_or(|(b, _)| if b < want { w > b } else { w >= want && w < b }) { *best = Some((w, i)) }
        w == want
    };
    let mut best = None;
    for kind in [ICON_SMALL2, ICON_SMALL, ICON_BIG] {
        let mut r = 0usize;
        SendMessageTimeoutW(h, WM_GETICON, WPARAM(kind as usize), LPARAM(0), SMTO_ABORTIFHUNG, 100, Some(&mut r));
        if r != 0 && take(&mut best, HICON(r as *mut c_void)) { break }
    }
    if best.is_none() {
        for idx in [GCLP_HICONSM, GCLP_HICON] {
            let r = GetClassLongPtrW(h, idx);
            if r != 0 && take(&mut best, HICON(r as *mut c_void)) { break }
        }
    }
    if let Some((_, i)) = best { return (i, h) }
    // the shell's small icon comes at the scaled size (its image lists follow our DPI)
    // ponytail: exe icons are never freed (one small icon per distinct app ever opened).
    let mut fi = SHFILEINFOW::default();
    SHGetFileInfoW(PCWSTR(wide(exe).as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut fi), size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_SMALLICON);
    (fi.hIcon, HWND::default())
}

/// What groups a window on the taskbar: its exe, except for Store apps, whose windows all belong to
/// ApplicationFrameHost.exe: those go by the hosted app's AppUserModelID ("app:<aumid>"), else by
/// the exe of the app's CoreWindow inside the frame.
unsafe fn task_key(h: HWND) -> String {
    let exe = exe_of(h);
    // only frame windows pay for the property store lookup; everything else stays one OpenProcess
    if !exe.rsplit('\\').next().is_some_and(|n| n.eq_ignore_ascii_case("ApplicationFrameHost.exe")) { return exe }
    if let Some(id) = apps::aumid_of(h) { return format!("app:{id}") }
    match FindWindowExW(Some(h), None, w!("Windows.UI.Core.CoreWindow"), None) {
        Ok(core) if !core.is_invalid() => exe_of(core),
        _ => exe,
    }
}

/// The icon for a task's window, as `icon_of`; Store apps get their cached icon, which is ours.
unsafe fn task_icon(h: HWND, key: &str) -> (HICON, HWND) {
    match key.strip_prefix("app:") {
        Some(id) => apps::icon(id).map_or_else(|| icon_of(h, &exe_of(h)), |i| (i, HWND::default())),
        None => icon_of(h, key),
    }
}

/// One entry per running app, in first-seen order; windows inside an entry are in z-order.
unsafe fn refresh_tasks(st: &mut St) {
    let mut wins: Vec<HWND> = Vec::new();
    let _ = EnumWindows(Some(enum_cb), LPARAM(&mut wins as *mut Vec<HWND> as isize));
    for t in &mut st.tasks { t.wins.clear() }
    for h in wins {
        let key = task_key(h);
        match st.tasks.iter_mut().find(|t| t.key == key) {
            Some(t) => t.wins.push(h),
            None => {
                let (icon, icon_from) = task_icon(h, &key);
                st.tasks.push(Task { key, wins: vec![h], icon, icon_from });
            }
        }
    }
    st.tasks.retain(|t| !t.wins.is_empty());
    for t in &mut st.tasks {
        // the window that lent the icon has closed (the app's other windows remain): its icon may be gone too
        if !t.icon_from.is_invalid() && !t.wins.contains(&t.icon_from) {
            (t.icon, t.icon_from) = task_icon(t.wins[0], &t.key);
        }
    }
    st.fg = GetForegroundWindow();
}

unsafe fn activate(st: &St, i: usize) {
    let Some(t) = st.tasks.get(i) else { return };
    let top = t.wins[0];
    if top != st.fg {
        if IsIconic(top).as_bool() { let _ = ShowWindow(top, SW_RESTORE); }
        let _ = SetForegroundWindow(top);
    } else if t.wins.len() > 1 {
        let _ = SetForegroundWindow(t.wins[t.wins.len() - 1]); // cycle through the group
    } else {
        let _ = PostMessageW(Some(top), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
    }
}

// ---------------------------------------------------------------- system bits

/// Volume control of the default output (eRender) or microphone (eCapture).
// ponytail: the bar re-opens the output once a minute rather than on device-change callbacks,
// so its mute icon can lag up to a minute after switching output device.
unsafe fn endpoint(flow: EDataFlow) -> Option<IAudioEndpointVolume> {
    let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    e.GetDefaultAudioEndpoint(flow, eConsole).ok()?.Activate(CLSCTX_ALL, None).ok()
}

// ---------------------------------------------------------------- sys stats

struct Stats { idle: u64, busy: u64, rx: u64, tx: u64, at: std::time::Instant, text: String }

fn rate(bytes: u64, secs: f64) -> String {
    let b = bytes as f64 / secs.max(0.1);
    if b >= 1048576.0 { format!("{:.0} MB/s", b / 1048576.0) } else if b >= 1024.0 { format!("{:.0} KB/s", b / 1024.0) } else { format!("{b:.0} B/s") }
}

/// Read CPU, memory and network counters; speeds and CPU % come from the change since `prev`.
unsafe fn sample_stats(prev: Option<&Stats>) -> Stats {
    use windows::Win32::NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp};
    let ft = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    let _ = GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u));
    let (idle, busy) = (ft(i), ft(k) + ft(u) - ft(i)); // kernel time includes idle time
    let mut mem = windows::Win32::System::SystemInformation::MEMORYSTATUSEX { dwLength: size_of::<windows::Win32::System::SystemInformation::MEMORYSTATUSEX>() as u32, ..zeroed() };
    let _ = windows::Win32::System::SystemInformation::GlobalMemoryStatusEx(&mut mem);
    let (mut rx, mut tx) = (0u64, 0u64);
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if GetIfTable2(&mut table).is_ok() {
        let t = &*table;
        for row in std::slice::from_raw_parts(t.Table.as_ptr(), t.NumEntries as usize) {
            // physical adapters only: filter layers repeat the same traffic
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            if flags & 1 != 0 && flags & 2 == 0 && row.OperStatus == IfOperStatusUp {
                rx += row.InOctets;
                tx += row.OutOctets;
            }
        }
        FreeMibTable(table as *const c_void);
    }
    let at = std::time::Instant::now();
    let text = match prev {
        Some(p) => {
            let secs = at.duration_since(p.at).as_secs_f64();
            let (di, db) = (idle.saturating_sub(p.idle), busy.saturating_sub(p.busy));
            let cpu = db * 100 / (di + db).max(1);
            format!("CPU {cpu}%   RAM {}%   \u{2193} {} \u{2191} {}", mem.dwMemoryLoad, rate(rx.saturating_sub(p.rx), secs), rate(tx.saturating_sub(p.tx), secs))
        }
        None => format!("CPU -   RAM {}%", mem.dwMemoryLoad),
    };
    Stats { idle, busy, rx, tx, at, text }
}

/// Put the stats plugin on the bar (first on the right island) or take it off; saved to settings.
unsafe fn set_stats(on: bool) {
    settings::update(|s| {
        s.left.retain(|p| p != "stats");
        s.right.retain(|p| p != "stats");
        if on { s.right.insert(0, "stats".into()) }
    });
    settings_changed();
}

/// The settings were changed from inside rbar (settings window, control center): the bar follows.
unsafe fn settings_changed() {
    with(|st| {
        register_hotkeys(st.hwnd);
        st.stats = cfg().has("stats").then(|| sample_stats(st.stats.as_ref()));
        st.net = cfg().has("network").then(|| net::read());
        arrange(st);
        paint(st);
    });
    prefs::refresh();
}

/// Let go of the bar's hotkeys, so the settings window can record a new combination.
unsafe fn pause_hotkeys() {
    with(|st| for id in [1, 2] { let _ = UnregisterHotKey(Some(st.hwnd), id); });
}

/// Native menus (right-click, power plan pickers) in dark mode, via uxtheme's unnamed exports.
unsafe fn dark_menus() {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else { return };
    if let Some(set_mode) = GetProcAddress(ux, PCSTR(135 as *const u8)) {
        let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
        set_mode(2); // ForceDark
    }
    if let Some(flush) = GetProcAddress(ux, PCSTR(136 as *const u8)) {
        let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
        flush();
    }
}

/// Native popup menu at the cursor; returns the index picked. `true` items get a check mark.
unsafe fn pick(owner: HWND, items: &[(String, bool)]) -> Option<usize> {
    let m = CreatePopupMenu().ok()?;
    for (i, (label, checked)) in items.iter().enumerate() {
        let flags = if *checked { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(m, flags, i + 1, PCWSTR(wide(label).as_ptr()));
    }
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    let _ = SetForegroundWindow(owner); // so the menu closes when clicking elsewhere
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, owner, None);
    let _ = DestroyMenu(m);
    (cmd.0 > 0).then(|| cmd.0 as usize - 1)
}

/// Press the keys in order, release in reverse.
unsafe fn combo(keys: &[VIRTUAL_KEY]) {
    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..zeroed() } },
    };
    let inputs: Vec<INPUT> = keys.iter().map(|&k| key(k, false)).chain(keys.iter().rev().map(|&k| key(k, true))).collect();
    SendInput(&inputs, size_of::<INPUT>() as i32);
}

/// Open a URI or folder. Goes through explorer.exe because ShellExecute in-process
/// pulls ~17 MB of shell DLLs into the bar for good.
fn shell(target: &str) {
    let _ = Command::new("explorer.exe").arg(target).spawn();
}

fn random_wallpaper() {
    let files = wall::files();
    if files.is_empty() { return }
    let pick = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos() as usize) % files.len();
    wall::apply(files[pick].clone());
}

// ---------------------------------------------------------------- layout + drawing

/// A text plugin (all but workspaces and taskbar) as one segment; None when it has nothing to show.
unsafe fn seg(st: &St, id: &str) -> Option<Seg> {
    let icon = |kind, glyph: char| Some(Seg { kind, pad: 6, parts: vec![part(F_ICON, glyph, ICON, 0)] });
    match id {
        "launcher" => icon(Kind::Launch, '\u{E71E}'),
        "lang" => lang_seg(st),
        "media" => media_seg(st),
        "stats" => st.stats.as_ref().map(|s| Seg { kind: Kind::Stats, pad: 12, parts: vec![part(F_TEXT, s.text.as_str(), 0xcccccc, 0)] }),
        "tray" => Some(Seg { kind: Kind::Tray, pad: 8, parts: vec![part(F_SMALL, '\u{E972}', ICON, 0)] }),
        "wallpaper" => icon(Kind::Wall, '\u{E7AA}'),
        "quota" => Some(Seg { kind: Kind::Quota, pad: 6, parts: quota_parts(st) }),
        "network" => st.net.as_ref().map(|n| net::seg(n, cfg().plugins.network.name != st.net_alt)),
        "battery" => battery_seg(st),
        "volume" => icon(Kind::Volume, if st.muted { '\u{E74F}' } else { '\u{E995}' }),
        "clock" => Some(Seg { kind: Kind::Clock, pad: 11, parts: vec![part(F_TEXT, clock_text(st), FG, 0)] }),
        "control" => icon(Kind::Control, '\u{E712}'),
        _ if id.starts_with("script:") => script_seg(&id[7..]),
        _ => None, // workspaces and taskbar draw themselves (place); unknown ids draw nothing
    }
}

fn quota_parts(st: &St) -> Vec<Part> {
    let nb = "\u{A0}\u{A0}";
    match quota_view(st.quota.as_ref(), now()) {
        None => {
            let mut p = vec![part(F_NERD, '\u{F0766}', MUTED, 0), part(F_TEXT, format!("{nb}-"), MUTED, 0)];
            if st.quota_alt {
                let hint = if cfg().plugins.quota.script.is_empty() { "no usage script - set one in Settings" } else { "not connected - run claude in a terminal to log in" };
                p.push(part(F_TEXT, format!("{nb}{hint}"), FG, 0))
            }
            p
        }
        Some((five, week, updated)) => {
            // both limits, each a pie and its percentage: 5-hour first, then 7-day
            let mut p = Vec::new();
            for (i, l) in [&five, &week].into_iter().enumerate() {
                p.push(part(F_NERD, l.glyph, l.color, 0));
                p.push(part(F_TEXT, format!("{nb}{}", l.text), l.color, if i == 0 { 10 } else { 0 }));
            }
            if st.quota_alt {
                p.push(part(F_TEXT, format!("{nb}{nb}5h resets {}  |  7d resets {}  |  updated {updated}", five.reset, week.reset), FG, 0));
            }
            p
        }
    }
}

unsafe fn battery_seg(st: &St) -> Option<Seg> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    if GetSystemPowerStatus(&mut ps).is_err() || ps.BatteryFlag & 128 != 0 || ps.BatteryLifePercent > 100 { return None }
    let (pct, plugged) = (ps.BatteryLifePercent, ps.ACLineStatus == 1);
    let (glyph, color) = match pct {
        _ if plugged => ('\u{E83E}', ICON),
        0..=10 => ('\u{E850}', 0xef4747),
        11..=25 => ('\u{E852}', 0xf9c74f),
        26..=75 => ('\u{E855}', ICON),
        76..=95 => ('\u{E858}', ICON),
        _ => ('\u{E83F}', ICON),
    };
    let mut label = format!("{pct}%");
    if st.bat_alt {
        label += " | ";
        label += &match ps.BatteryLifeTime {
            _ if plugged => "plugged in".to_string(),
            u32::MAX => "-".to_string(),
            secs => remaining(secs as i64),
        };
    }
    Some(Seg { kind: Kind::Battery, pad: 6, parts: vec![part(F_ICON, glyph, color, 4), part(F_TEXT, label, FG, 0)] })
}

/// "14:05" or "2:05 PM".
fn hm(h: u16, m: u16, h24: bool) -> String {
    if h24 { format!("{h:02}:{m:02}") } else { format!("{}:{m:02} {}", (h + 11) % 12 + 1, if h < 12 { "AM" } else { "PM" }) }
}

/// The time, with the date in front when the settings say so (middle click flips it).
unsafe fn clock_text(st: &St) -> String {
    let o = cfg().plugins.clock.clone();
    let t = GetLocalTime();
    let time = hm(t.wHour, t.wMinute, o.h24);
    if st.clock_alt == o.date { return time }
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{}, {:02} {} {time}", DAYS[t.wDayOfWeek as usize % 7], t.wDay, MONTHS[(t.wMonth as usize + 11) % 12])
}

/// The plugin ids on each island, in order (a copy, so no settings lock is held while drawing).
fn layout() -> (Vec<String>, Vec<String>) {
    let s = cfg();
    (s.left.clone(), s.right.clone())
}

/// Everything that can change between timer ticks, to skip repaints when nothing did.
unsafe fn signature(st: &St) -> String {
    let mut s = format!("{:?}{:?}", st.ws, st.fg.0);
    for t in &st.tasks { s += &t.key }
    let (left, right) = layout();
    for id in left.iter().chain(&right) {
        if let Some(seg) = seg(st, id) { for p in seg.parts { s += &p.text } }
    }
    s
}

/// DrawTextW, but nothing at all for no text: Windows reads the first character even at length 0.
unsafe fn draw_text(dc: HDC, s: &str, mut rc: RECT, flags: DRAW_TEXT_FORMAT) {
    let mut w: Vec<u16> = s.encode_utf16().collect();
    if !w.is_empty() { DrawTextW(dc, &mut w, &mut rc, flags | DT_NOPREFIX); }
}

/// Draw (or just measure) one run of text, vertically centred on the bar; returns its width.
/// Logical pixels in and out: GDI measures physical ones, rounded up here so the text fits the room laid out for it.
unsafe fn text(dc: HDC, font: HFONT, x: i32, s: &str, color: u32, draw: bool) -> i32 {
    SelectObject(dc, font.into());
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut size = SIZE::default();
    let _ = GetTextExtentPoint32W(dc, &w, &mut size);
    if draw {
        SetTextColor(dc, cref(color));
        let rc = RECT { left: px(x), top: 0, right: px(x) + size.cx, bottom: px(H - 1) };
        draw_text(dc, s, rc, DT_SINGLELINE | DT_VCENTER | DT_NOCLIP);
    }
    (size.cx as f32 / scale()).ceil() as i32
}

/// Draw text vertically centred on `cy`, either starting at `x` or centred on it (logical pixels).
unsafe fn label(dc: HDC, f: usize, x: i32, cy: i32, s: &str, color: u32, centered: bool) {
    SelectObject(dc, font(f).into());
    SetTextColor(dc, cref(color));
    let (top, bottom) = (px(cy - 20), px(cy + 20));
    let (rc, align) = if centered {
        (RECT { left: px(x - 200), top, right: px(x + 200), bottom }, DT_CENTER)
    } else {
        (RECT { left: px(x), top, right: px(x + 400), bottom }, DT_LEFT)
    };
    draw_text(dc, s, rc, DT_SINGLELINE | DT_VCENTER | align);
}

/// How much (0..=1) of pixel (x, y) the rounded rectangle x0..x1, y0..y1 covers.
fn rounded(x: i32, y: i32, x0: i32, x1: i32, y0: i32, y1: i32, r: f32) -> f32 {
    let dx = ((x as f32 + 0.5 - (x0 + x1) as f32 / 2.0).abs() - ((x1 - x0) as f32 / 2.0 - r)).max(0.0);
    let dy = ((y as f32 + 0.5 - (y0 + y1) as f32 / 2.0).abs() - ((y1 - y0) as f32 / 2.0 - r)).max(0.0);
    (r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0)
}

/// A 32-bit bitmap we draw into with GDI and by hand, then hand to a layered window.
/// Its size (`w`, `h`, `px`) is physical pixels; the drawing methods take logical ones.
// ponytail: a fresh bitmap per repaint (270 KB for the bar; repaints are rare).
// Keep one around if repaints ever become frequent.
struct Canvas { dc: HDC, bmp: HBITMAP, old: HGDIOBJ, px: &'static mut [u32], w: i32, h: i32 }

impl Canvas {
    /// A canvas of `w` x `h` physical pixels (popups pass `px(W)`, `px(HT)`).
    unsafe fn new(w: i32, h: i32) -> Option<Canvas> {
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..zeroed() },
            ..zeroed()
        };
        let dc = CreateCompatibleDC(None);
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let old = SelectObject(dc, bmp.into());
        SetBkMode(dc, TRANSPARENT);
        let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize); // starts all zero
        Some(Canvas { dc, bmp, old, px, w, h })
    }

    /// Anti-aliased rounded rectangle, blended over what is already there (logical pixels).
    unsafe fn pill(&mut self, x0: i32, x1: i32, y0: i32, y1: i32, r: f32, rgb: u32) {
        self.fill(px(x0), px(x1), px(y0), px(y1), r * scale(), rgb)
    }

    /// Rounded box with a 1 px edge (logical); the edge is as thick on every side at any scale.
    #[allow(clippy::too_many_arguments)]
    unsafe fn boxed(&mut self, x0: i32, x1: i32, y0: i32, y1: i32, r: f32, edge: u32, fill: u32) {
        let (x0, x1, y0, y1, r, t) = (px(x0), px(x1), px(y0), px(y1), r * scale(), px(1));
        self.fill(x0, x1, y0, y1, r, edge);
        self.fill(x0 + t, x1 - t, y0 + t, y1 - t, r - t as f32, fill);
    }

    /// A 1 px divider from x0 to x1 with its top at y (logical), equally thick wherever it is.
    unsafe fn line(&mut self, x0: i32, x1: i32, y: i32, rgb: u32) {
        self.fill(px(x0), px(x1), px(y), px(y) + px(1), 0.5, rgb)
    }

    /// Draw `icon` `size` logical pixels square at (x, y).
    // ponytail: DrawIconEx stretches the icon's one image to fit. Above 100% the callers fetch icons
    // at the scaled size where that's cheap (icon_of, apps.rs, the shell's image lists); an app that
    // only has a 16 px icon (tray icons of DPI-unaware apps) looks soft.
    unsafe fn draw_icon(&self, x: i32, y: i32, icon: HICON, size: i32) {
        let _ = DrawIconEx(self.dc, px(x), px(y), icon, px(size), px(size), 0, None, DI_NORMAL);
    }

    /// Blend a square of premultiplied BGRA pixels, `px(size)` on a side, at (x, y) logical.
    unsafe fn image(&mut self, x: i32, y: i32, size: i32, src: &[u8]) {
        let _ = GdiFlush();
        let (x, y, n) = (px(x), px(y), px(size));
        if src.len() != (n * n * 4) as usize { return }
        for (i, s) in src.chunks_exact(4).enumerate() {
            let (dx, dy) = (x + i as i32 % n, y + i as i32 / n);
            if s[3] == 0 || dx < 0 || dy < 0 || dx >= self.w || dy >= self.h { continue }
            let p = &mut self.px[(dy * self.w + dx) as usize];
            let ch = |k: usize| (s[k] as u32 + (*p >> (8 * k) & 0xff) * (255 - s[3] as u32) / 255).min(255) << (8 * k);
            *p = ch(2) | ch(1) | ch(0);
        }
    }

    /// `pill` in physical pixels.
    unsafe fn fill(&mut self, x0: i32, x1: i32, y0: i32, y1: i32, r: f32, rgb: u32) {
        let _ = GdiFlush(); // GDI batches; keep its drawing ordered with ours
        let c = r.ceil() as i32; // only the corners need the coverage worked out
        for y in y0.max(0)..y1.min(self.h) {
            for x in x0.max(0)..x1.min(self.w) {
                if (y >= y0 + c && y < y1 - c) || (x >= x0 + c && x < x1 - c) {
                    self.px[(y * self.w + x) as usize] = rgb;
                    continue;
                }
                let a = rounded(x, y, x0, x1, y0, y1, r);
                let p = &mut self.px[(y * self.w + x) as usize];
                let ch = |shift: u32| {
                    let (old, new) = ((*p >> shift & 0xff) as f32, (rgb >> shift & 0xff) as f32);
                    ((old + (new - old) * a) as u32) << shift
                };
                *p = ch(16) | ch(8) | ch(0);
            }
        }
    }

    /// Set alpha to a rounded rectangle (radius `r` logical) filling the canvas. Edge pixels were
    /// painted over black, so their colour is already scaled by the same coverage (premultiplied).
    unsafe fn clip_round(&mut self, r: f32) {
        let r = r * scale();
        let _ = GdiFlush();
        let c = r.ceil() as i32;
        for y in 0..self.h {
            for x in 0..self.w {
                let inside = (y >= c && y < self.h - c) || (x >= c && x < self.w - c);
                let a = if inside { 255 } else { (rounded(x, y, 0, self.w, 0, self.h, r) * 255.0) as u32 };
                let p = &mut self.px[(y * self.w + x) as usize];
                *p = *p & 0xff_ffff | a << 24;
            }
        }
    }

    /// Show the bitmap as the layered window `hwnd` at screen position (x, y).
    unsafe fn present(self, hwnd: HWND, x: i32, y: i32) { self.present_alpha(hwnd, x, y, 255) }

    /// Only the bottom `rows` physical rows, for the bar sliding in and out at the top of the screen.
    unsafe fn present_bottom(self, hwnd: HWND, x: i32, y: i32, rows: i32) {
        let (pos, size, src) = (POINT { x, y }, SIZE { cx: self.w, cy: rows }, POINT { x: 0, y: self.h - rows });
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..zeroed() };
        let _ = UpdateLayeredWindow(hwnd, None, Some(&pos), Some(&size), Some(self.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
    }

    /// Same, with the whole window faded to `alpha`. Keeps the canvas, for animations.
    unsafe fn present_alpha(&self, hwnd: HWND, x: i32, y: i32, alpha: u8) {
        let (pos, size, src) = (POINT { x, y }, SIZE { cx: self.w, cy: self.h }, POINT::default());
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8, ..zeroed() };
        let _ = UpdateLayeredWindow(hwnd, None, Some(&pos), Some(&size), Some(self.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Opacity (0..=255) of the bar shape at a pixel: top rail plus the two islands, each with an
/// S-curve on its inner side; square where it meets the screen edge. Physical pixels throughout.
fn cover(x: i32, y: i32, left_end: i32, right_start: i32, w: i32) -> u32 {
    let (rail, r) = (px(RAIL), R * scale());
    if y < rail { return 255 }
    let (mut px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    let mut end = left_end as f32;
    if x >= w / 2 { (px, end) = (w as f32 - px, (w - right_start) as f32) } // mirror the right island
    let mid = rail as f32 + r;
    let dist = |cx: f32, cy: f32| ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
    let a = if px >= end + r { 0.0 }
        else if px > end { if py < mid { dist(end + r, mid) - r + 0.5 } else { 0.0 } } // concave, under the rail
        else if px > end - r && py > mid { r - dist(end - r, mid) + 0.5 } // convex bottom corner
        else { 1.0 };
    (a.clamp(0.0, 1.0) * 255.0) as u32
}

/// Draw plugin `id` with its left edge at `x` and return where the next plugin starts.
/// With `draw` false it only measures (nothing is drawn or recorded in `items`).
unsafe fn place(st: &St, c: &mut Canvas, id: &str, x: i32, items: &mut Vec<Item>, draw: bool) -> i32 {
    let dc = c.dc;
    match id {
        "workspaces" => {
            let accent = cfg().accent();
            let mut x = x + 6;
            for i in 0..st.ws.0 {
                let (dot, color) = if i == st.ws.1 { (32, accent) } else { (12, WS_IDLE) };
                if draw {
                    c.pill(x + 3, x + 3 + dot, 12, 24, 6.0, color);
                    items.push(Item { x0: x, x1: x + dot + 6, kind: Kind::Ws(i) });
                }
                x += dot + 6;
            }
            x + 13 + 6
        }
        "taskbar" => {
            let mut x = x;
            for (i, t) in st.tasks.iter().enumerate() {
                let active = t.wins.contains(&st.fg);
                let width = if active { 50 } else { 34 };
                x += 2;
                if draw {
                    if active || st.hover == Some(Kind::Task(i)) { c.pill(x, x + width, 5, 31, 12.0, PILL) }
                    c.draw_icon(x + (width - 16) / 2, 10, t.icon, 16);
                    items.push(Item { x0: x, x1: x + width, kind: Kind::Task(i) });
                }
                x += width + 2;
            }
            x
        }
        _ => {
            let Some(seg) = seg(st, id) else { return x };
            let step = |w: i32, gap: i32| if gap == OVER { 0 } else { w + gap };
            let width: i32 = 2 * seg.pad + seg.parts.iter().map(|p| step(text(dc, font(p.font), 0, &p.text, 0, false), p.gap)).sum::<i32>();
            if draw {
                if seg.kind == Kind::Stats { c.pill(x + 2, x + width - 2, 7, H - 7, 10.0, 0x0d0d0d) }
                if st.hover == Some(seg.kind) { c.pill(x, x + width, 4, H - 4, 14.0, PILL) }
                let mut cx = x + seg.pad;
                for p in &seg.parts { cx += step(text(dc, font(p.font), cx, &p.text, p.color, true), p.gap) }
                items.push(Item { x0: x, x1: x + width, kind: seg.kind });
            }
            x + width
        }
    }
}

/// Draw both islands' plugins: the left one from the screen edge rightwards, the right one from
/// the other edge inwards. Returns the clickable items and where each island's flat part ends (logical).
unsafe fn islands(st: &St, c: &mut Canvas, left: &[String], right: &[String]) -> (Vec<Item>, i32, i32) {
    let mut items = Vec::new();
    let mut x = 0;
    for id in left { x = place(st, c, id, x, &mut items, true) }
    let left_end = if left.is_empty() { 0 } else { x + 6 + 12 };
    let total: i32 = right.iter().map(|id| place(st, c, id, 0, &mut Vec::new(), false)).sum();
    // the bar's width in logical pixels, rounded up: the screen's last pixel column still hits the last plugin
    let w = lg(c.w - 1) + 1;
    let mut x = w - total;
    let right_start = if right.is_empty() { w } else { x - 12 };
    for id in right { x = place(st, c, id, x, &mut items, true) }
    (items, left_end, right_start)
}

unsafe fn paint(st: &mut St) {
    let w = st.w;
    if w <= 0 || st.rows == 0 { return } // hidden: drawn afresh when it comes back
    let Some(mut c) = Canvas::new(w, px(H)) else { return };
    let (left, right) = layout();
    let (items, left_end, right_start) = islands(st, &mut c, &left, &right);
    st.items = items;

    // GDI leaves alpha at 0: stamp the bar shape into the alpha channel
    let _ = GdiFlush();
    let (left_end, right_start) = (px(left_end), px(right_start).min(w));
    for y in 0..c.h {
        for x in 0..w {
            let p = &mut c.px[(y * w + x) as usize];
            *p = match cover(x, y, left_end, right_start, w) {
                255 => *p | 0xff00_0000,
                a => a << 24, // edge pixels are plain black, so premultiplied colour is 0
            };
        }
    }
    c.present_bottom(st.hwnd, st.x, st.y, st.rows);
}

// ---------------------------------------------------------------- system tray
//
// Apps hand their tray icons to whichever "Shell_TrayWnd" window is topmost. We keep a hidden
// window of that class on top, note every icon that goes past, and pass each message on to the
// real taskbar so Windows' own tray keeps working. (Same approach as glzr-io's systray-util.)

const TRAY_COLS: usize = 5;
const TRAY_CELL: i32 = 36; // 16px icon + 10px padding
const TRAY_PAD: i32 = 4;
const POPUP_BG: u32 = 0x1c1c1c;
const POPUP_EDGE: u32 = 0x3a3a3a;
const POPUP_HOVER: u32 = 0x333333;

struct TrayIcon { hwnd: HWND, uid: u32, guid: GUID, msg: u32, version: u32, icon: HICON, hidden: bool }
struct Tray { popup: HWND, icons: Vec<TrayIcon>, hover: Option<usize>, x: i32, y: i32 }

impl Tray {
    fn shown(&self) -> impl Iterator<Item = &TrayIcon> {
        self.icons.iter().filter(|i| !i.hidden && !i.icon.is_invalid() && !system_icon(&i.guid))
    }
    /// The popup's size, logical.
    fn size(&self) -> (i32, i32) {
        let n = self.shown().count().max(1);
        let (cols, rows) = (n.min(TRAY_COLS) as i32, n.div_ceil(TRAY_COLS) as i32);
        (cols * TRAY_CELL + 2 * TRAY_PAD, rows * TRAY_CELL + 2 * TRAY_PAD)
    }
    fn cell_at(&self, x: i32, y: i32) -> Option<usize> {
        let (col, row) = ((x - TRAY_PAD).div_euclid(TRAY_CELL), (y - TRAY_PAD).div_euclid(TRAY_CELL));
        if col < 0 || row < 0 || col >= TRAY_COLS as i32 { return None }
        let i = row as usize * TRAY_COLS + col as usize;
        (i < self.shown().count()).then_some(i)
    }
}

/// Windows' own volume / network / battery icons; the bar already shows those (YASB hid them too).
fn system_icon(g: &GUID) -> bool {
    (0x7820AE73..=0x7820AE78).contains(&g.data1) && g.data2 == 0x23E3 && g.data3 == 0x4229
}

thread_local!(static TRAY: RefCell<Tray> = const {
    RefCell::new(Tray { popup: HWND(std::ptr::null_mut()), icons: Vec::new(), hover: None, x: 0, y: 0 })
});

fn tray<T>(f: impl FnOnce(&mut Tray) -> T) -> Option<T> {
    TRAY.with(|t| t.try_borrow_mut().ok().map(|mut t| f(&mut t)))
}

/// What Shell_NotifyIcon sends: NOTIFYICONDATAW, but with 32-bit handles.
#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyData {
    cb: u32, hwnd: u32, uid: u32, flags: u32, msg: u32, hicon: u32, tip: [u16; 128], state: u32, state_mask: u32,
    info: [u16; 256], version: u32, info_title: [u16; 64], info_flags: u32, guid: GUID, balloon_icon: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct TrayMsg { magic: i32, kind: u32, data: NotifyData }

/// Apply one add / modify / set-version / delete to our icon list.
unsafe fn on_tray_msg(m: &TrayMsg) {
    let d = &m.data;
    let hwnd = HWND(d.hwnd as i32 as isize as *mut c_void);
    let by_guid = d.flags & NIF_GUID.0 != 0 && d.guid != GUID::zeroed();
    let visible = tray(|t| {
        let pos = t.icons.iter().position(|i| if by_guid { i.guid == d.guid } else { i.hwnd == hwnd && i.uid == d.uid });
        if m.kind == NIM_DELETE.0 {
            if let Some(p) = pos { let _ = DestroyIcon(t.icons.remove(p).icon); }
        } else if [NIM_ADD.0, NIM_MODIFY.0, NIM_SETVERSION.0].contains(&m.kind) {
            let p = pos.unwrap_or_else(|| {
                t.icons.push(TrayIcon { hwnd, uid: d.uid, guid: if by_guid { d.guid } else { GUID::zeroed() }, msg: 0, version: 0, icon: HICON::default(), hidden: false });
                t.icons.len() - 1
            });
            let i = &mut t.icons[p];
            if !hwnd.is_invalid() { (i.hwnd, i.uid) = (hwnd, d.uid) }
            if d.flags & NIF_MESSAGE.0 != 0 { i.msg = d.msg }
            if d.flags & NIF_ICON.0 != 0 {
                // keep our own copy: the app is free to destroy its icon right after the call
                if let Ok(copy) = CopyIcon(HICON(d.hicon as i32 as isize as *mut c_void)) {
                    let _ = DestroyIcon(i.icon);
                    i.icon = copy;
                }
            }
            if d.flags & NIF_TIP.0 != 0 {
                let tip = String::from_utf16_lossy(&d.tip[..d.tip.iter().position(|&c| c == 0).unwrap_or(128)]);
                if let Some(vi) = unikey_mode(&tip) {
                    UNIKEY.store(i.hwnd.0 as isize, Relaxed);
                    UNIKEY_VI.store(vi, Relaxed);
                }
            }
            if d.flags & NIF_STATE.0 != 0 && d.state_mask & NIS_HIDDEN.0 != 0 { i.hidden = d.state & NIS_HIDDEN.0 != 0 }
            if m.kind == NIM_SETVERSION.0 { i.version = d.version }
        }
        IsWindowVisible(t.popup).as_bool()
    });
    if visible == Some(true) { tray(|t| paint_tray(t)); }
    with(|st| repaint_if_changed(st)); // the keyboard plugin may show UniKey's new mode
}

unsafe extern "system" fn spy_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER && wp.0 == 2 {
        // ask once the message loop is running: a request sent during startup goes unanswered
        let _ = KillTimer(Some(h), 2);
        announce();
        return LRESULT(0);
    }
    if msg == WM_TIMER {
        // the real taskbar keeps raising itself; stay above it so apps find us first
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        return LRESULT(0);
    }
    if msg == WM_COPYDATA {
        if let Some(cd) = (lp.0 as *const COPYDATASTRUCT).as_ref() {
            if cd.dwData == 1 && cd.cbData as usize >= 8 + 24 {
                // older apps send a shorter NOTIFYICONDATA: copy what came, the rest stays zero
                let mut m: TrayMsg = zeroed();
                std::ptr::copy_nonoverlapping(cd.lpData as *const u8, &mut m as *mut TrayMsg as *mut u8, (cd.cbData as usize).min(size_of::<TrayMsg>()));
                on_tray_msg(&m);
            } else if cd.dwData == 3 && cd.cbData >= 8 {
                // "where is my icon?" (apps place their flyouts with this): say it is under the cursor
                let mut p = POINT::default();
                let _ = GetCursorPos(&mut p);
                let corner = if std::ptr::read_unaligned((cd.lpData as *const i32).add(1)) == 1 { 0 } else { px(16) };
                return LRESULT(((p.x + corner) as u16 as isize) | ((p.y + corner) as u16 as isize) << 16);
            }
        }
    }
    // everything the taskbar would care about goes on to the real one (appbar messages included)
    let real = FindWindowExW(None, Some(h), w!("Shell_TrayWnd"), None).ok().filter(|r| !r.is_invalid());
    match (real, msg) {
        (Some(real), WM_COPYDATA | WM_ACTIVATEAPP | WM_COMMAND | WM_USER) => SendMessageW(real, msg, Some(wp), Some(lp)),
        (Some(real), m) if m > WM_USER => {
            let _ = PostMessageW(Some(real), msg, wp, lp);
            DefWindowProcW(h, msg, wp, lp)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

unsafe fn paint_tray(t: &Tray) {
    let (w, h) = t.size();
    let Some(mut c) = Canvas::new(px(w), px(h)) else { return };
    c.boxed(0, w, 0, h, 8.0, POPUP_EDGE, POPUP_BG);
    for (i, icon) in t.shown().enumerate() {
        let (x, y) = (TRAY_PAD + (i % TRAY_COLS) as i32 * TRAY_CELL, TRAY_PAD + (i / TRAY_COLS) as i32 * TRAY_CELL);
        if t.hover == Some(i) { c.pill(x, x + TRAY_CELL, y, y + TRAY_CELL, 6.0, POPUP_HOVER) }
        c.draw_icon(x + 10, y + 10, icon.icon, 16); // whatever size the app gave the tray: a DPI-unaware app's is soft above 100%
    }
    c.clip_round(8.0);
    c.present(t.popup, t.x, t.y);
}

/// Open the popup centred under screen x `cx` with its top at `top` (physical), or close it if it is open.
unsafe fn toggle_tray(cx: i32, top: i32) {
    let Some(popup) = tray(|t| t.popup) else { return };
    if IsWindowVisible(popup).as_bool() {
        let _ = ShowWindow(popup, SW_HIDE);
        return;
    }
    let ready = tray(|t| {
        t.icons.retain(|i| {
            let alive = IsWindow(Some(i.hwnd)).as_bool(); // apps that crashed never removed their icon
            if !alive { let _ = DestroyIcon(i.icon); }
            alive
        });
        let w = px(t.size().0);
        (t.x, t.y, t.hover) = ((cx - w / 2).clamp(px(4), GetSystemMetrics(SM_CXSCREEN) - w - px(4)), top, None);
        paint_tray(t);
        t.shown().count() > 0
    });
    if ready == Some(true) {
        let _ = ShowWindow(popup, SW_SHOW);
        let _ = SetForegroundWindow(popup); // so clicking anywhere else closes it
    }
}

/// Pass a mouse event on to the app that owns the icon, the way the taskbar would.
unsafe fn tray_click(i: usize, mouse: u32) {
    let Some(Some((hwnd, uid, cb, version))) = tray(|t| t.shown().nth(i).map(|i| (i.hwnd, i.uid, i.msg, i.version))) else { return };
    if cb == 0 || !IsWindow(Some(hwnd)).as_bool() { return }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let _ = AllowSetForegroundWindow(pid); // lets the app's menu or window come to the front
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    let send = |m: u32| {
        // version 4 icons get the cursor position and (event, id); older ones get id and event
        let (w, l) = if version > 3 {
            ((p.x as u16 as usize) | (p.y as u16 as usize) << 16, ((m & 0xffff) | (uid & 0xffff) << 16) as i32 as isize)
        } else {
            (uid as usize, m as isize)
        };
        let _ = SendNotifyMessageW(hwnd, cb, WPARAM(w), LPARAM(l));
    };
    send(mouse);
    if version >= 3 {
        match mouse {
            WM_LBUTTONUP => send(NIN_SELECT),
            WM_RBUTTONUP => send(WM_CONTEXTMENU),
            _ => {}
        }
    }
}

unsafe extern "system" fn popup_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = lg_xy(lp);
    let set_hover = |k: Option<usize>| {
        tray(|t| {
            if k != t.hover {
                t.hover = k;
                paint_tray(t);
            }
        });
    };
    match msg {
        WM_MOUSEMOVE => {
            set_hover(tray(|t| t.cell_at(x, y)).flatten());
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => set_hover(None),
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { let _ = ShowWindow(h, SW_HIDE); }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => { let _ = ShowWindow(h, SW_HIDE); }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP => {
            if let Some(i) = tray(|t| t.cell_at(x, y)).flatten() { tray_click(i, msg) }
        }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Create the hidden tray window and the popup, then ask running apps to (re)announce their icons.
unsafe fn start_tray(inst: HINSTANCE) {
    let spy_class = WNDCLASSW { lpfnWndProc: Some(spy_proc), hInstance: inst, lpszClassName: w!("Shell_TrayWnd"), ..zeroed() };
    let popup_class = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(popup_proc), hInstance: inst, lpszClassName: w!("rbar-tray"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..zeroed() };
    RegisterClassW(&spy_class);
    RegisterClassW(&popup_class);
    let Ok(popup) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-tray"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
    let Ok(spy) = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("Shell_TrayWnd"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
    tray(|t| t.popup = popup);
    // be on top *before* asking: apps answer within milliseconds and would find Explorer's tray instead
    let _ = SetWindowPos(spy, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    SetTimer(Some(spy), 1, 200, None);
    SetTimer(Some(spy), 2, 500, None);
}

/// Ask every app to (re)send its tray icon.
unsafe fn announce() {
    let created = TASKBAR_CREATED.load(Relaxed);
    let _ = SendNotifyMessageW(HWND_BROADCAST, created, WPARAM(0), LPARAM(0));
    // broadcasts skip message-only windows, which is where many apps (Steam, Riot...) keep their icon
    let mut after = None;
    while let Ok(h) = FindWindowExW(Some(HWND_MESSAGE), after, None, None) {
        if h.is_invalid() { break }
        let _ = PostMessageW(Some(h), created, WPARAM(0), LPARAM(0));
        after = Some(h);
    }
}

// ---------------------------------------------------------------- our own tray icon

const WM_TRAY: u32 = WM_APP + 3;
static ICON_FILE: &[u8] = include_bytes!("../assets/rbar.ico");

/// The frame of rbar.ico for a 32 px icon at the display scaling (the smallest at least that big).
/// Its frames are PNGs, which CreateIconFromResourceEx takes as they are.
unsafe fn app_icon() -> Option<HICON> {
    let u32_at = |i: usize| -> Option<u32> { Some(u32::from_le_bytes(ICON_FILE.get(i..i + 4)?.try_into().ok()?)) };
    let n = ICON_FILE.get(4).copied()? as usize;
    let size = |e: usize| ICON_FILE.get(e).map_or(0, |&b| if b == 0 { 256 } else { b as i32 }); // 0 means 256
    let e = (0..n).map(|k| 6 + 16 * k).filter(|&e| size(e) >= px(32)).min_by_key(|&e| size(e))?;
    let (len, off, s) = (u32_at(e + 8)? as usize, u32_at(e + 12)? as usize, size(e));
    CreateIconFromResourceEx(ICON_FILE.get(off..off + len)?, true, 0x30000, s, s, IMAGE_FLAGS(0)).ok()
}

/// Put (or take away) rbar's own icon in the tray; the tray window above relays it to Windows' tray
/// and to the popup on the bar. Also re-run when Explorer restarts.
unsafe fn tray_icon(hwnd: HWND, add: bool) {
    let mut nid = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..zeroed() };
    if add {
        let Some(icon) = app_icon() else { return };
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = icon;
        for (d, c) in nid.szTip.iter_mut().zip("rbar - click for settings or exit".encode_utf16()) { *d = c }
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        let _ = DestroyIcon(icon); // the tray keeps its own copy
    } else {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

// ---------------------------------------------------------------- window

/// Reserve the strip at the top of the primary screen (stacks under any other appbar). With
/// auto-hide nothing is reserved: windows get the whole screen and the bar slides over them.
unsafe fn dock(st: &mut St) {
    let mut abd = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: st.hwnd,
        uEdge: ABE_TOP,
        rc: RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN), bottom: px(H) },
        ..zeroed()
    };
    // the request goes in memory shared with the first Shell_TrayWnd, which must be Explorer's and
    // not our spy: that can pass the message on, but Explorer couldn't read it
    let spy = FindWindowW(w!("Shell_TrayWnd"), None).ok().filter(|&h| {
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        pid == GetCurrentProcessId()
    });
    let spy_to = |z| if let Some(h) = spy { let _ = SetWindowPos(h, Some(z), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); };
    spy_to(HWND_BOTTOM);
    SHAppBarMessage(ABM_QUERYPOS, &mut abd);
    abd.rc.bottom = abd.rc.top + px(H);
    if !st.auto { SHAppBarMessage(ABM_SETPOS, &mut abd); }
    spy_to(HWND_TOPMOST);
    (st.x, st.y, st.w) = (abd.rc.left, abd.rc.top, abd.rc.right - abd.rc.left);
}

// ---------------------------------------------------------------- auto-hide

const PEEK: usize = 2; // timer: looks for the mouse, and moves the bar while it slides

/// Whether the bar should be out, `ms` after the mouse came or went. `busy`: something of ours is
/// open under it. The short wait at the edge lets the mouse pass by, or click a tab up there.
fn wanted(out: bool, over: bool, busy: bool, ms: u128) -> bool {
    if out { over || busy || ms < 500 } else { over && ms >= 120 }
}

/// The next step of the slide from `rows` to `to`: quick, then easing in.
fn slide(rows: i32, to: i32) -> i32 {
    let d = to - rows;
    rows + d.signum() * ((d.abs() * 2 + 4) / 5)
}

/// Follow the auto-hide setting.
unsafe fn arrange(st: &mut St) {
    let on = cfg().autohide;
    if on == st.auto { return }
    (st.auto, st.out, st.rows, st.over, st.since) = (on, true, px(H), false, Instant::now());
    if on { SetTimer(Some(st.hwnd), PEEK, 100, None); } else { let _ = KillTimer(Some(st.hwnd), PEEK); }
    // sign up afresh: that gives back the strip, and `dock` claims one only without auto-hide
    let _ = ShowWindow(st.hwnd, SW_SHOWNOACTIVATE);
    let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: st.hwnd, uCallbackMessage: WM_APPBAR, ..zeroed() };
    SHAppBarMessage(ABM_REMOVE, &mut abd);
    SHAppBarMessage(ABM_NEW, &mut abd);
    dock(st);
    paint(st);
}

// ponytail: asks for the mouse position ten times a second. A 1 px window at the edge would be told
// instead, but it would swallow clicks on whatever is up there.
unsafe fn peek(st: &mut St, p: POINT) {
    let deep = if st.out { px(H) } else { 1 };
    let over = (st.x..st.x + st.w).contains(&p.x) && (st.y..st.y + deep).contains(&p.y)
        // not in the way of a game, or of a window being dragged to the top
        && (st.out || !st.full && GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0);
    if over != st.over { (st.over, st.since) = (over, Instant::now()) }
    let mut pid = 0;
    GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
    let out = wanted(st.out, over, pid == GetCurrentProcessId(), st.since.elapsed().as_millis());
    if out != st.out {
        st.out = out;
        SetTimer(Some(st.hwnd), PEEK, 15, None);
    }
    let to = if out { px(H) } else { 0 };
    if st.rows == to { return }
    let hidden = st.rows == 0;
    st.rows = slide(st.rows, to);
    paint(st);
    if hidden { let _ = SetWindowPos(st.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW); }
    if st.rows == 0 { let _ = ShowWindow(st.hwnd, SW_HIDE); }
    if st.rows == to { SetTimer(Some(st.hwnd), PEEK, 100, None); }
}

unsafe fn tick(st: &mut St) {
    st.ticks += 1;
    // ask the server for fresh numbers every minute; pick up any rewrite of the file within a tick
    if st.ticks % 30 == 1 && cfg().has("quota") { fetch_quota() }
    let seen = quota_file().metadata().and_then(|m| m.modified()).ok();
    if seen != st.quota_seen {
        st.quota_seen = seen;
        st.quota = load_quota();
    }
    if st.ticks % 30 == 0 || st.vol.is_none() {
        st.vol = endpoint(eRender);
    }
    if let Some(m) = st.vol.as_ref().and_then(|v| v.GetMute().ok()) { st.muted = m.as_bool() }
    if settings::reload_if_changed() {
        register_hotkeys(st.hwnd);
        arrange(st);
        st.sig.clear(); // order, accent or clock options may have changed: repaint
        prefs::refresh();
    }
    st.stats = cfg().has("stats").then(|| sample_stats(st.stats.as_ref()));
    st.net = cfg().has("network").then(|| net::read());
    run_due_scripts(st.hwnd.0 as isize);
    // ponytail: polls the media sessions every tick; subscribe to their change events if it ever shows in CPU
    if cfg().has("media") { media::send(media::Cmd::Refresh, st.hwnd) } else { st.media = None }
    refresh_tasks(st);
    repaint_if_changed(st);
}

/// Paint, unless nothing on the bar changed since the last paint.
unsafe fn repaint_if_changed(st: &mut St) {
    let sig = signature(st);
    if sig != st.sig {
        st.sig = sig;
        paint(st);
    }
}

/// Handle a click or wheel step on `kind`. Returns true when the caller should show the menu.
unsafe fn act(st: &mut St, kind: Option<Kind>, btn: Btn) -> bool {
    use {Btn::*, Kind::*};
    match (kind, btn) {
        // The other popups YASB drew itself (launcher, calendar, control center, audio menu)
        // open the Windows equivalents here.
        (Some(Launch), Left) => search::toggle(),
        (Some(Launch), Middle) => combo(&[VK_LWIN, VK_S]), // Windows' own search
        (Some(Ws(i)), Left) if KOMOREBI_UP.load(Relaxed) => komorebi_focus(i),
        // the neighbours on the bar's monitor, wrapping round like cycle-workspace
        (Some(Ws(_)), WheelUp) if KOMOREBI_UP.load(Relaxed) => komorebi_focus((st.ws.1 + st.ws.0.max(1) - 1) % st.ws.0.max(1)),
        (Some(Ws(_)), WheelDown) if KOMOREBI_UP.load(Relaxed) => komorebi_focus((st.ws.1 + 1) % st.ws.0.max(1)),
        (Some(Ws(i)), Left) => shift_desktop(i as isize - st.ws.1 as isize),
        (Some(Ws(_)), WheelUp) => shift_desktop(-1),
        (Some(Ws(_)), WheelDown) => shift_desktop(1),
        (Some(Task(i)), Left) => activate(st, i),
        (Some(Tray), Left) => {
            let arrow = st.items.iter().find(|i| i.kind == Tray).map_or(st.w / 2, |i| px((i.x0 + i.x1) / 2));
            toggle_tray(st.x + arrow, st.y + px(H + 6));
        }
        (Some(Wall), Left) => wall::toggle(),
        (Some(Wall), Middle) => shell(&cfg().plugins.wallpaper.dir.clone()),
        (Some(Wall), Right) => random_wallpaper(),
        (Some(Quota), Left) => st.quota_alt = !st.quota_alt,
        (Some(Quota), Right) => {
            fetch_quota();
        }
        (Some(Network), Left) => {
            let icon = st.items.iter().find(|i| i.kind == Network).map_or(st.w / 2, |i| px((i.x0 + i.x1) / 2));
            radio::toggle_under(radio::Page::Wifi, st.x + icon, st.y + px(H + 6));
        }
        (Some(Network), Middle) => st.net_alt = !st.net_alt,
        (Some(Battery), Left) => st.bat_alt = !st.bat_alt,
        (Some(Volume), Left) => {
            let icon = st.items.iter().find(|i| i.kind == Volume).map_or(st.w / 2, |i| px((i.x0 + i.x1) / 2));
            vol::toggle(st.x + icon, st.y + px(H + 6));
        }
        (Some(Volume), Right) => {
            combo(&[VK_VOLUME_MUTE]);
            st.muted = !st.muted; // the next tick confirms
        }
        (Some(Volume), WheelUp) => combo(&[VK_VOLUME_UP]),
        (Some(Volume), WheelDown) => combo(&[VK_VOLUME_DOWN]),
        (Some(Clock), Left) => shell("ms-actioncenter:"),
        (Some(Clock), Middle) => st.clock_alt = !st.clock_alt,
        (Some(Control), Left) => cc::toggle(st.x + st.w - px(8), st.y + px(H + 8)),
        (Some(Lang), Left) => switch_lang(),
        (Some(Media), Left) => media::send(media::Cmd::Toggle, st.hwnd),
        (Some(Media), Middle) => media::send(media::Cmd::Switch(1), st.hwnd),
        (Some(Media), WheelUp) => media::send(media::Cmd::Prev, st.hwnd),
        (Some(Media), WheelDown) => media::send(media::Cmd::Next, st.hwnd),
        (Some(Script(i)), Left) => click_script(i, st.hwnd.0 as isize),
        (_, Right) => return true,
        _ => return false,
    }
    paint(st);
    false
}

/// One bit per hotkey id (1 << id) that Windows refused at the last registration.
static HOTKEYS_FAILED: AtomicU32 = AtomicU32::new(0);
fn hotkey_failed(id: i32) -> bool { HOTKEYS_FAILED.load(Relaxed) & 1 << id != 0 }

/// (Re)register the wallpaper picker (id 1) and search (id 2) hotkeys from the settings.
/// An empty or unreadable one is left off; one that Windows refuses is noted in HOTKEYS_FAILED.
unsafe fn register_hotkeys(h: HWND) {
    let s = cfg().plugins.clone();
    let keys = [(1, &s.wallpaper.hotkey), (2, &s.launcher.hotkey)];
    // free both first, so swapping the two combinations doesn't find the other one still held
    for (id, _) in keys { let _ = UnregisterHotKey(Some(h), id); }
    let mut failed = 0;
    for (id, key) in keys {
        if let Some((mods, vk)) = settings::hotkey(key) {
            if RegisterHotKey(Some(h), id, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk).is_err() { failed |= 1 << id }
        }
    }
    HOTKEYS_FAILED.store(failed, Relaxed);
}

unsafe fn menu(h: HWND) {
    match pick(h, &[("Settings".into(), false), ("Exit rbar".into(), false)]) {
        Some(0) => prefs::open(),
        Some(1) => { let _ = DestroyWindow(h); }
        _ => {}
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let x = (lp.0 & 0xffff) as i16 as i32; // physical: client x, or screen x for the wheel
    let hit = |st: &St, x: i32| { let x = lg(x); st.items.iter().find(|i| x >= i.x0 && x < i.x1).map(|i| i.kind) };
    match msg {
        WM_TIMER if wp.0 == PEEK => {
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_ok() { with(|st| peek(st, p)); }
        }
        WM_TIMER => { with(|st| tick(st)); }
        WM_HOTKEY if wp.0 == 2 => search::toggle(), // Alt+Space
        WM_HOTKEY => wall::toggle(), // Alt+E, YASB's gallery shortcut
        WM_MOUSEMOVE => {
            with(|st| {
                let k = hit(st, x);
                if k != st.hover {
                    st.hover = k;
                    paint(st);
                }
            });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => {
            with(|st| {
                st.hover = None;
                paint(st);
            });
        }
        WM_LBUTTONUP | WM_MBUTTONUP | WM_RBUTTONUP | WM_MOUSEWHEEL => {
            let wheel_up = (wp.0 >> 16) as i16 > 0;
            let show_menu = with(|st| {
                let (btn, x) = match msg {
                    WM_LBUTTONUP => (Btn::Left, x),
                    WM_MBUTTONUP => (Btn::Middle, x),
                    WM_RBUTTONUP => (Btn::Right, x),
                    _ => (if wheel_up { Btn::WheelUp } else { Btn::WheelDown }, x - st.x), // wheel gives screen coords
                };
                let k = hit(st, x);
                act(st, k, btn)
            });
            if show_menu == Some(true) { menu(h) }
        }
        WM_APPBAR if wp.0 as u32 == ABN_FULLSCREENAPP => {
            with(|st| st.full = lp.0 != 0);
            // step behind fullscreen games and video
            let z = if lp.0 != 0 { HWND_BOTTOM } else { HWND_TOPMOST };
            let _ = SetWindowPos(h, Some(z), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        WM_APPBAR | WM_DISPLAYCHANGE => {
            if msg == WM_DISPLAYCHANGE || wp.0 as u32 == ABN_POSCHANGED {
                with(|st| {
                    dock(st);
                    paint(st);
                });
            }
        }
        WM_OPEN_SETTINGS => prefs::open(),
        WM_SCRIPT_DONE => { with(|st| paint(st)); }
        apps::WM_APPS => {
            with(|st| {
                // Store apps that started before the cache existed get their real icon now
                for t in &mut st.tasks {
                    if let Some(icon) = t.key.strip_prefix("app:").and_then(apps::icon).filter(|&i| i != t.icon) {
                        (t.icon, t.icon_from) = (icon, HWND::default());
                    }
                }
                paint(st);
            });
            search::apps_changed();
        }
        media::WM_MEDIA => {
            with(|st| {
                st.media = if cfg().has("media") { media::NOW.lock().ok().and_then(|n| n.clone()) } else { None };
                repaint_if_changed(st);
            });
        }
        WM_KOMOREBI => {
            with(|st| {
                st.ws = (wp.0, lp.0 as usize);
                paint(st);
            });
        }
        WM_TRAY => {
            if matches!(lp.0 as u32 & 0xffff, WM_LBUTTONUP | WM_RBUTTONUP) { menu(h) }
        }
        WM_DESTROY => {
            tray_icon(h, false);
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: h, ..zeroed() };
            SHAppBarMessage(ABM_REMOVE, &mut abd);
            PostQuitMessage(0);
        }
        // Explorer restarted (or we announced ourselves): it has forgotten our reserved strip
        _ if msg == TASKBAR_CREATED.load(Relaxed) => {
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: h, uCallbackMessage: WM_APPBAR, ..zeroed() };
            SHAppBarMessage(ABM_NEW, &mut abd);
            tray_icon(h, true); // also the first add: start_tray broadcasts this message at startup
            with(|st| {
                dock(st);
                paint(st);
            });
        }
        // created / destroyed / activated / keyboard layout / replaced (title-change spam is ignored)
        _ if msg == SHELLHOOK.load(Relaxed) && matches!(wp.0 & 0x7fff, 1 | 2 | 4 | 8 | 13) => {
            let front = with(|st| {
                refresh_tasks(st);
                paint(st);
                let task = st.tasks.iter().find(|t| t.wins.contains(&st.fg))?;
                // Explorer also owns the Run box, file operations and so on: only its folder windows are File Explorer
                let mut class = [0u16; 16];
                let n = GetClassNameW(st.fg, &mut class) as usize;
                (!task.key.to_lowercase().ends_with(r"\explorer.exe") || String::from_utf16_lossy(&class[..n]) == "CabinetWClass").then(|| task.key.clone())
            });
            if let Some(key) = front.flatten() { search::used(&key) }
        }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe fn init_fonts() {
    let font = |face: PCWSTR, size: i32, weight: i32| {
        CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, face)
    };
    let fonts = [
        font(w!("Segoe UI Variable Text"), 12, 600),
        font(w!("Segoe Fluent Icons"), 16, 400),
        font(w!("Segoe Fluent Icons"), 12, 400),
        font(w!("JetBrainsMono NFP"), 18, 400),
        font(w!("Segoe Fluent Icons"), 14, 400),
        font(w!("Segoe UI Variable Text"), 13, 600),
        font(w!("Segoe UI Variable Text"), 11, 600),
        font(w!("Segoe UI Variable Display"), 20, 400),
        font(w!("Segoe UI Variable Text"), 12, 400),
        font(w!("Segoe UI Variable Text"), 13, 400),
    ];
    let _ = FONTS.set(fonts.map(|f| f.0 as usize));
}

fn main() {
    unsafe {
        init_scale(); // first, for every mode: `rbar --apps` caches its icons at the scaled size too
        // `rbar --pick folder|file`: the settings window's path picker, in its own short-lived process
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).is_some_and(|a| a == "--pick") { return prefs::pick_main(args.get(2).map_or("file", |s| s.as_str())) }
        // `rbar --apps`: refresh the Store apps cache (apps.rs), likewise out of the bar's process
        if args.get(1).is_some_and(|a| a == "--apps") { return apps::main() }
        // Started by a sign-in task we can be up before Explorer. Our tray window is a second
        // "Shell_TrayWnd", so let Explorer make the real one first. Gives up after 30 s (no Explorer).
        for _ in 0..600 {
            if !GetShellWindow().is_invalid() && FindWindowW(w!("Shell_TrayWnd"), None).is_ok_and(|h| !h.is_invalid()) { break }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Ok(h) = FindWindowW(w!("rbar"), None).map_err(|_| ()).and_then(|h| if h.is_invalid() { Err(()) } else { Ok(h) }) {
            // already running: `rbar --settings` opens its settings window
            if args.get(1).is_some_and(|a| a == "--settings") {
                let _ = AllowSetForegroundWindow(u32::MAX);
                let _ = PostMessageW(Some(h), WM_OPEN_SETTINGS, WPARAM(0), LPARAM(0));
            }
            return;
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        settings::load();
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: w!("rbar"), hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, w!("rbar"), w!("rbar"), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };

        init_fonts();
        dark_menus();

        let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: hwnd, uCallbackMessage: WM_APPBAR, ..zeroed() };
        SHAppBarMessage(ABM_NEW, &mut abd);
        ST.with(|s| {
            *s.borrow_mut() = Some(St {
                hwnd, x: 0, y: 0, w: 0, tasks: Vec::new(), fg: HWND::default(), ws: (0, 0), items: Vec::new(), hover: None,
                quota: None, quota_seen: None, quota_alt: false, bat_alt: false, clock_alt: false, net_alt: false, muted: false, vol: None, stats: None, media: None, net: None, ticks: 0, sig: String::new(), auto: false, out: true, rows: px(H), over: false, since: Instant::now(), full: false,
            })
        });
        with(|st| {
            arrange(st); // first, so auto-hide never moves the windows
            dock(st);
            tick(st); // first read of mute state and windows, then the first paint
        });
        SHELLHOOK.store(RegisterWindowMessageW(w!("SHELLHOOK")), Relaxed);
        let _ = RegisterShellHookWindow(hwnd);
        SetTimer(Some(hwnd), 1, 2000, None);
        register_hotkeys(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Relaxed);
        start_tray(inst);
        apps::start(hwnd);
        let raw = hwnd.0 as isize;
        std::thread::spawn(move || komorebi_thread(raw));
        std::thread::spawn(move || desktops_thread(raw));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg); // WM_KEYDOWN -> WM_CHAR, for typing into search
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_matches_the_powershell_widget() {
        let q: Quota = serde_json::from_str(
            r#"{"updated":1000,"rate_limits":{"five_hour":{"used_percentage":51,"resets_at":8200},"seven_day":{"used_percentage":29,"resets_at":90000}}}"#,
        ).unwrap();
        let (five, week, updated) = quota_view(Some(&q), 1000).unwrap();
        assert_eq!((five.glyph, five.color, five.text.as_str()), ('\u{F0AA2}', 0xf9c74f, "51%")); // slice 5 of 8, yellow
        assert_eq!((week.glyph, week.color, week.text.as_str()), ('\u{F0AA0}', 0x4ade80, "29%")); // slice 3, green
        assert_eq!((five.reset.as_str(), week.reset.as_str(), updated.as_str()), ("2h 0m", "1d 0h", "just now"));
        let (five, _, _) = quota_view(Some(&q), 9000).unwrap(); // 5-hour window has reset
        assert_eq!((five.glyph, five.text.as_str()), ('\u{F0766}', "0%"));
        assert!(quota_view(None, 0).is_none());
    }

    #[test]
    fn windows_desktop_index() {
        let (a, b, c) = ([1u8; 16], [2u8; 16], [3u8; 16]);
        let ids = [a, b, c].concat();
        assert_eq!(desktop_index(&ids, &b), (3, 1));
        assert_eq!(desktop_index(&ids, &[9; 16]), (3, 0)); // unknown current id
        assert_eq!(desktop_index(&[], &[]), (1, 0)); // never had a second desktop
    }

    #[test]
    fn komorebi_state_gives_primary_monitor_workspaces() {
        let line = r#"{"event":{"type":"FocusWorkspaceNumber","content":2},"state":{"is_paused":false,"monitors":{"elements":[
            {"name":"side","size":{"left":-1366,"top":110,"right":1366,"bottom":768},"workspaces":{"elements":[{"name":"a"},{}],"focused":0}},
            {"name":"main","size":{"left":0,"top":0,"right":1920,"bottom":1080},"workspaces":{"elements":[{},{},{}],"focused":2}}],"focused":1}}}"#;
        assert_eq!(parse_ws(&line.replace('\n', "")), Some((3, 2, 1))); // "main" is komorebi's monitor 1
        assert_eq!(parse_ws("not json"), None);
    }

    fn idle_bar() -> St {
        St {
            hwnd: HWND::default(), x: 0, y: 0, w: 1920, tasks: Vec::new(), fg: HWND::default(), ws: (3, 1), items: Vec::new(), hover: None,
            quota: None, quota_seen: None, quota_alt: false, bat_alt: false, clock_alt: false, net_alt: false, muted: false, vol: None, stats: None, media: None,
            net: Some(net::Net { link: net::Link::Wired, internet: true }), // fixed, whatever this machine is on
            ticks: 0, sig: String::new(), auto: false, out: true, rows: px(H), over: false, since: Instant::now(), full: false,
        }
    }

    /// Kinds of the clickable items, minus the battery (only there on machines that have one).
    fn kinds(items: &[Item]) -> Vec<Kind> { items.iter().map(|i| i.kind).filter(|k| *k != Kind::Battery).collect() }

    #[test]
    fn default_layout_keeps_the_old_bar_order() {
        let s = settings::Settings::default();
        unsafe {
            let mut c = Canvas::new(1920, H).unwrap();
            let (items, left_end, right_start) = islands(&idle_bar(), &mut c, &s.left, &s.right);
            use Kind::*;
            assert_eq!(kinds(&items), [Launch, Ws(0), Ws(1), Ws(2), Lang, Tray, Wall, Network, Volume, Clock, Control]);
            assert_eq!(items[0].x0, 0);
            assert_eq!(items.last().unwrap().x1, 1920); // right island ends at the screen edge
            assert!(left_end < right_start);
            assert_eq!(right_start, items.iter().find(|i| i.kind == Lang).unwrap().x0 - 12);
        }
    }

    #[test]
    fn layout_follows_the_settings() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        unsafe {
            let mut c = Canvas::new(1920, H).unwrap();
            let (items, left_end, right_start) = islands(&idle_bar(), &mut c, &[], &ids(&["clock", "launcher", "no-such-plugin", "tray"]));
            assert_eq!(kinds(&items), [Kind::Clock, Kind::Launch, Kind::Tray]);
            assert_eq!(left_end, 0); // empty island: nothing but the rail
            assert!(items.windows(2).all(|w| w[0].x1 == w[1].x0)); // packed, no gaps
            let (items, _, right_start2) = islands(&idle_bar(), &mut c, &ids(&["clock"]), &[]);
            assert_eq!(kinds(&items), [Kind::Clock]);
            assert_eq!(right_start2, 1920);
            assert!(right_start < 1920);
        }
    }

    #[test]
    fn script_output_and_unikey_tips() {
        assert_eq!(first_line(b"\r\n  \r\n 21\xc2\xb0C  \r\nmore\r\n"), "21\u{b0}C");
        assert_eq!(first_line(b""), "");
        assert_eq!(first_line("x".repeat(80).as_bytes()).chars().count(), 60);
        assert_eq!(sh("echo hi there").output().map(|o| first_line(&o.stdout)).unwrap(), "hi there");
        assert_eq!(sh(r#""C:\Windows\System32\where.exe" "cmd.exe""#).output().map(|o| first_line(&o.stdout).to_lowercase()).unwrap(), r"c:\windows\system32\cmd.exe");
        assert_eq!(unikey_mode("Click to turn off Vietnamese mode"), Some(true));
        assert_eq!(unikey_mode("Click to turn on Vietnamese mode"), Some(false));
        assert_eq!(unikey_mode("Volume: 40%"), None);
        assert_eq!(fit("abc", 3), "abc");
        assert_eq!(fit("abcd", 3), "ab\u{2026}");
    }

    #[test]
    fn media_segment() {
        let mut st = idle_bar();
        assert!(media_seg(&st).is_none()); // nothing playing: hidden
        st.media = Some(media::Now { title: "Song".into(), artist: "Band".into(), playing: true, can: [true; 3], thumb: None });
        assert_eq!(media_seg(&st).unwrap().parts[1].text, "Song \u{2013} Band");
        st.media.as_mut().unwrap().artist = "Unknown Artist".into();
        assert_eq!(media_seg(&st).unwrap().parts[1].text, "Song");
    }

    #[test]
    fn clock_formats() {
        assert_eq!(hm(14, 5, true), "14:05");
        assert_eq!(hm(14, 5, false), "2:05 PM");
        assert_eq!(hm(0, 30, false), "12:30 AM");
        assert_eq!(hm(12, 0, false), "12:00 PM");
    }

    #[test]
    fn scaling_rounds_the_same_way_everywhere() {
        let at = |s: f32| [0, 1, 2, 3, 4, 36].map(|v| px_at(v, s));
        assert_eq!(at(1.0), [0, 1, 2, 3, 4, 36]);
        assert_eq!(at(1.25), [0, 1, 3, 4, 5, 45]); // halves round up: 2.5 -> 3
        assert_eq!(at(1.5), [0, 2, 3, 5, 6, 54]);
        assert_eq!(at(1.75), [0, 2, 4, 5, 7, 63]);
        for v in -50..3000 { assert_eq!((px_at(v, 1.0), lg_at(v, 1.0)), (v, v)) } // 100%: untouched
        for s in [1.25, 1.5, 1.75, 2.0, 120.0 / 96.0 * 1.1] {
            for v in -100..4000 {
                assert!(px_at(v + 1, s) > px_at(v, s), "{s}: logical {v} has no physical pixel");
                assert_eq!(lg_at(px_at(v, s), s), v, "{s}: an edge drawn at {v} hit-tests elsewhere");
            }
            for p in -100..7000 {
                let v = lg_at(p, s);
                assert!(px_at(v, s) <= p && p < px_at(v + 1, s), "{s}: physical {p} lands in logical {v}");
            }
            // the islands' round bottom corners end exactly on the bar's bottom edge, no seam under them
            if [1.25, 1.5, 1.75, 2.0].contains(&s) { assert_eq!(px_at(RAIL, s) as f32 + 2.0 * R * s, px_at(H, s) as f32) }
        }
    }

    #[test]
    fn only_corners_need_coverage() {
        for (x0, x1, y0, y1, r) in [(3, 60, 2, 40, 14.0f32), (0, 9, 0, 9, 4.5), (5, 8, 1, 30, 1.5), (0, 50, 7, 8, 0.5)] {
            let c = r.ceil() as i32;
            for y in y0..y1 { for x in x0..x1 {
                if (y >= y0 + c && y < y1 - c) || (x >= x0 + c && x < x1 - c) { assert_eq!(rounded(x, y, x0, x1, y0, y1, r), 1.0, "{x},{y} r{r}") }
            } }
        }
    }

    #[test]
    fn auto_hide_timing() {
        assert!(!wanted(false, true, false, 50) && wanted(false, true, false, 130)); // rest at the edge, not brush it
        assert!(!wanted(false, false, true, 9999)); // the search opening doesn't bring it out
        assert!(wanted(true, true, false, 9999) && wanted(true, false, true, 9999)); // stays under the mouse or a popup
        assert!(wanted(true, false, false, 400) && !wanted(true, false, false, 500)); // lingers, then goes
        for (from, to) in [(0, 36), (36, 0), (10, 63), (63, 0)] {
            let mut at = from;
            let steps = (1..).find(|_| { let was = at; at = slide(at, to); assert!((to - at).abs() < (to - was).abs()); at == to }).unwrap();
            assert!((5..=12).contains(&steps), "{steps}"); // 15 ms each
        }
    }

    /// A real window, far off screen: goes away, comes back when the mouse rests at its top edge.
    #[test]
    fn auto_hide_slides() {
        unsafe {
            let hwnd = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("Static"), w!(""), WS_POPUP | WS_VISIBLE, 0, 0, 0, 0, None, None, None, None).unwrap();
            let mut st = St { hwnd, x: -20000, w: 800, auto: true, ..idle_bar() };
            paint(&mut st);
            let run = |st: &mut St, y: i32, full: bool, ms: u128| {
                (st.full, st.since) = (full, Instant::now());
                let t = Instant::now();
                while t.elapsed().as_millis() < ms {
                    peek(st, POINT { x: -19500, y });
                    std::thread::sleep(Duration::from_millis(15));
                }
                let mut r = RECT::default();
                GetWindowRect(hwnd, &mut r).unwrap();
                IsWindowVisible(hwnd).as_bool().then_some((r.top, r.bottom - r.top))
            };
            let all = Some((0, px(H)));
            assert_eq!(run(&mut st, 10, false, 700), all); // under the mouse
            assert_eq!(run(&mut st, 500, false, 1000), None);
            assert_eq!(run(&mut st, 0, true, 400), None); // a game is in front
            assert_eq!(run(&mut st, 500, false, 50), None);
            assert_eq!(run(&mut st, 0, false, 700), all);
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn empty_text_draws_nothing() {
        unsafe {
            let k = Canvas::new(40, 40).unwrap();
            label(k.dc, F_TEXT, 0, 20, "", FG, true);
            cc::label_fit(k.dc, F_TEXT, 0, 40, 20, "", FG);
            assert_eq!(text(k.dc, font(F_TEXT), 0, "", FG, true), 0);
        }
    }

    #[test]
    fn bar_shape() {
        let (le, rs, w) = (200, 1640, 1920);
        assert_eq!(cover(900, 2, le, rs, w), 255); // rail
        assert_eq!(cover(900, 20, le, rs, w), 0); // gap between islands is see-through
        assert_eq!(cover(100, 20, le, rs, w), 255); // left island
        assert_eq!(cover(1800, 20, le, rs, w), 255); // right island
        assert_eq!(cover(199, 35, le, rs, w), 0); // rounded bottom corner
        assert_eq!(cover(0, 35, le, rs, w), 255); // square at the left screen edge
        assert_eq!(cover(w - 1, 35, le, rs, w), 255); // and the right
    }
}
