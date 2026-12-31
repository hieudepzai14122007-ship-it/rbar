//! The settings window (design/rbar-settings.figcraft). Layout tab: the plugins as chips on each
//! island; drag to reorder or move them, click one for its options. General tab: accent colour,
//! start with Windows, the settings file. Every change is saved to settings.json at once.

use super::*;
use std::sync::Mutex;

/// Every plugin: id, name in the window, Segoe Fluent Icons glyph. In their default order.
/// Script plugins ("script:<name>", from settings.json) come on top of these.
pub(crate) const PLUGINS: [(&str, &str, char); 14] = [
    ("launcher", "Launcher", '\u{E71E}'),
    ("workspaces", "Workspaces", '\u{E7C4}'),
    ("taskbar", "Taskbar", '\u{E8A9}'),
    ("stats", "Sys stats", '\u{E9D9}'),
    ("media", "Now playing", '\u{EC4F}'),
    ("lang", "Keyboard", '\u{E765}'),
    ("tray", "Tray", '\u{E972}'),
    ("wallpaper", "Wallpaper", '\u{E7AA}'),
    ("quota", "Claude quota", '\u{EC4A}'),
    ("network", "Network", '\u{E701}'),
    ("battery", "Battery", '\u{E83F}'),
    ("volume", "Volume", '\u{E995}'),
    ("clock", "Clock", '\u{E823}'),
    ("control", "Control center", '\u{E712}'),
];
const SWATCHES: [u32; 6] = [0x4cc2ff, 0xdb9ee5, 0x4ade80, 0xf9c74f, 0xff7b72, 0xe6e6e6];
const ZONES: [&str; 3] = ["Left island", "Right island", "Available"];

const W: i32 = 820;
const HT: i32 = 540;
const FOOT: i32 = HT - 53; // footer divider
const CARD_X: (i32, i32) = (20, 500);
const PANEL: (i32, i32, i32, i32) = (540, 800, 77, FOOT - 20); // options panel left, right, top, bottom
const CHIP_H: i32 = 32;
const GAP: i32 = 8;

const BG: u32 = 0x1c1c1c;
const EDGE: u32 = 0x3a3a3a;
const LINE: u32 = 0x2a2a2a;
const CARD: u32 = 0x171717;
const CARD_EDGE: u32 = 0x222222;
const CHIP: u32 = 0x262626;
const CHIP_HOVER: u32 = 0x303030;
const ON: u32 = 0x47aff5;
const RED: u32 = 0xef8a8a;
const RED_BG: u32 = 0x2a1d1d;
const OK: u32 = 0x4ade80;

const WM_PICKED: u32 = WM_APP + 30;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Opt { H24, Date, NetName, Folder, Script, Hotkey, AddRemove }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit { Tab(u8), Close, EditFile, Chip(usize), Opt(Opt), Swatch(usize), Startup, AutoHide, OpenFolder, Reset }

/// A chip as last painted: its zone (0 left, 1 right, 2 available), place in that list, and box.
struct Chip { zone: usize, idx: usize, id: String, rc: RECT }

struct Drag { id: String, w: i32, gx: i32, gy: i32, x: i32, y: i32, target: Option<(usize, usize)> }

struct Prefs {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    tab: u8,
    hover: Option<Hit>,
    hits: Vec<(RECT, Hit)>,
    chips: Vec<Chip>,
    cards: [RECT; 3],
    sel: Option<String>,
    press: Option<(usize, i32, i32)>, // chip pressed, and where; becomes a drag after a few pixels
    drag: Option<Drag>,
    recording: bool, // the hotkey box is waiting for keys
    clash: Option<String>, // while recording: the combination just pressed belongs to the other hotkey
}

thread_local!(static PREFS: RefCell<Option<Prefs>> = const { RefCell::new(None) });
// set while click() holds the state outside PREFS (a menu is open): the window exists, don't build another
thread_local!(static LENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

fn prefs<T>(f: impl FnOnce(&mut Prefs) -> T) -> Option<T> {
    PREFS.with(|p| p.try_borrow_mut().ok().and_then(|mut p| p.as_mut().map(f)))
}

// ---------------------------------------------------------------- pure helpers

fn info(id: &str) -> (String, char) {
    if let Some(name) = id.strip_prefix("script:") { return (name.into(), '\u{E756}') }
    PLUGINS.iter().find(|p| p.0 == id).map_or(("Unknown".into(), '\u{E9CE}'), |p| (p.1.into(), p.2))
}

/// Every plugin id there is: the built-in ones, then one per script in settings.json.
fn all_ids(s: &settings::Settings) -> Vec<String> {
    PLUGINS.iter().map(|p| p.0.to_string()).chain(s.plugins.scripts.keys().map(|k| format!("script:{k}"))).collect()
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let ch = |s: u32| ((((a >> s) & 0xff) as f32 * t + ((b >> s) & 0xff) as f32 * (1.0 - t)) as u32) << s;
    ch(16) | ch(8) | ch(0)
}

/// Wrap boxes of the given widths into rows between `left` and `right`, starting at `top`.
/// Returns each box's top-left and the bottom of the last row.
fn flow(widths: &[i32], left: i32, right: i32, top: i32) -> (Vec<(i32, i32)>, i32) {
    let (mut x, mut y, mut out) = (left, top, Vec::new());
    for &w in widths {
        if x > left && x + w > right { (x, y) = (left, y + CHIP_H + GAP) }
        out.push((x, y));
        x += w + GAP;
    }
    (out, if widths.is_empty() { top } else { y + CHIP_H })
}

/// Where a chip dropped at (px, py) goes among `rects` (in reading order): how many come before it.
fn insert_index(rects: &[RECT], px: i32, py: i32) -> usize {
    rects.iter().filter(|r| py > r.bottom + GAP / 2 || (py >= r.top - GAP / 2 && px > (r.left + r.right) / 2)).count()
}

/// Move plugin `id` to zone 0 (left) / 1 (right) at `idx`, or off the bar (zone 2).
fn move_to(left: &mut Vec<String>, right: &mut Vec<String>, id: &str, zone: usize, idx: usize) {
    left.retain(|p| p != id);
    right.retain(|p| p != id);
    if let Some(list) = match zone { 0 => Some(left), 1 => Some(right), _ => None } {
        list.insert(idx.min(list.len()), id.to_string());
    }
}

/// The three chip lists: left island, right island, and known plugins on neither.
fn zones(s: &settings::Settings) -> [Vec<String>; 3] {
    let avail = all_ids(s).into_iter().filter(|id| !s.has(id)).collect();
    [s.left.clone(), s.right.clone(), avail]
}

/// A key press as a settings hotkey ("Ctrl+Alt+E"); None for keys that can't be one.
/// Letters and digits need a modifier, so a bare key never steals typing.
fn hotkey_name(ctrl: bool, alt: bool, shift: bool, win: bool, vk: u32) -> Option<String> {
    let key = match vk {
        0x41..=0x5A | 0x30..=0x39 => char::from_u32(vk)?.to_string(),
        0x20 => "Space".into(),
        0x0D => "Enter".into(),
        0x09 => "Tab".into(),
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        _ => return None,
    };
    let mods: Vec<&str> = [(ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift"), (win, "Win")].into_iter().filter(|m| m.0).map(|m| m.1).collect();
    if mods.is_empty() && !(0x70..=0x87).contains(&vk) { return None }
    Some(mods.into_iter().chain([key.as_str()]).collect::<Vec<_>>().join("+"))
}

/// The other hotkey's name when it already is `keys` (the launcher's box asks about the wallpaper one,
/// and the other way round): Windows gives a combination to one hotkey only.
fn clash(s: &settings::Settings, launcher: bool, keys: &str) -> Option<&'static str> {
    let (other, name) = if launcher { (&s.plugins.wallpaper.hotkey, "wallpaper picker") } else { (&s.plugins.launcher.hotkey, "search") };
    let k = settings::hotkey(keys);
    (k.is_some() && k == settings::hotkey(other)).then_some(name)
}

/// Why hotkey `id` (1 wallpaper picker, 2 search) isn't working, when Windows refused it.
fn hotkey_problem(s: &settings::Settings, id: i32) -> Option<String> {
    if !hotkey_failed(id) { return None }
    let keys = if id == 2 { &s.plugins.launcher.hotkey } else { &s.plugins.wallpaper.hotkey };
    Some(clash(s, id == 2, keys).map_or("Taken by another app".into(), |other| format!("Already the {other} hotkey")))
}

// ---------------------------------------------------------------- start with Windows

const RUN: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

unsafe fn startup() -> bool {
    RegGetValueW(HKEY_CURRENT_USER, RUN, w!("rbar"), RRF_RT_REG_SZ, None, None, None) == ERROR_SUCCESS
}

unsafe fn set_startup(on: bool) {
    if on {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let v = wide(&format!("\"{exe}\""));
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN, w!("rbar"), REG_SZ.0, Some(v.as_ptr() as *const c_void), (v.len() * 2) as u32);
    } else {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, w!("rbar"));
    }
}

// ---------------------------------------------------------------- folder / file picker

static PICKED: Mutex<Option<(Opt, String)>> = Mutex::new(None);

/// Ask a short-lived `rbar --pick folder|file` for a path, off the UI thread, so the shell's file
/// dialog libraries never load into the bar itself. The answer comes back as WM_PICKED.
fn ask_path(win: HWND, opt: Opt) {
    let (win, kind) = (win.0 as isize, if opt == Opt::Folder { "folder" } else { "file" });
    std::thread::spawn(move || {
        let Ok(exe) = std::env::current_exe() else { return };
        unsafe { let _ = AllowSetForegroundWindow(u32::MAX); } // let the dialog come to the front
        let Ok(out) = Command::new(exe).args(["--pick", kind]).output() else { return };
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() { return }
        *PICKED.lock().unwrap_or_else(|e| e.into_inner()) = Some((opt, path));
        unsafe { let _ = PostMessageW(Some(HWND(win as *mut c_void)), WM_PICKED, WPARAM(0), LPARAM(0)); }
    });
}

/// `rbar --pick folder|file`: show the Windows picker and print the chosen path.
pub(crate) unsafe fn pick_main(kind: &str) {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let Ok(d) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_ALL) else { return };
    let opts = if kind == "folder" { FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM } else { FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM };
    let _ = d.SetOptions(opts);
    if d.Show(None).is_err() { return }
    let Ok(item) = d.GetResult() else { return };
    let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) else { return };
    use std::io::Write;
    let _ = std::io::stdout().write_all(p.to_string().unwrap_or_default().as_bytes());
    CoTaskMemFree(Some(p.0 as *const c_void));
}

// ---------------------------------------------------------------- drawing

unsafe fn measure(dc: HDC, f: usize, s: &str) -> i32 { text(dc, font(f), 0, s, 0, false) }

unsafe fn chip_w(dc: HDC, id: &str) -> i32 {
    let (name, glyph) = info(id);
    11 + measure(dc, F_ICON14, &glyph.to_string()) + 7 + measure(dc, F_TEXT, &name) + 13
}

/// One plugin chip at (x, y); `look`: 0 normal, 1 hovered, 2 selected, 3 off the bar.
unsafe fn chip(k: &mut Canvas, id: &str, x: i32, y: i32, w: i32, look: u8, accent: u32) {
    let dc = k.dc;
    let (name, glyph) = info(id);
    match look {
        2 => k.boxed(x, x + w, y, y + CHIP_H, 16.0, accent, mix(accent, CARD, 0.16)),
        3 => k.pill(x, x + w, y, y + CHIP_H, 16.0, 0x1f1f1f),
        1 => k.pill(x, x + w, y, y + CHIP_H, 16.0, CHIP_HOVER),
        _ => k.pill(x, x + w, y, y + CHIP_H, 16.0, CHIP),
    }
    let (ic, tc) = match look { 2 => (accent, FG), 3 => (MUTED, 0xa0a0a0), _ => (ICON, FG) };
    let g = glyph.to_string();
    label(dc, F_ICON14, x + 11, y + CHIP_H / 2, &g, ic, false);
    label(dc, F_TEXT, x + 11 + measure(dc, F_ICON14, &g) + 7, y + CHIP_H / 2, &name, tc, false);
}

pub(crate) unsafe fn toggle(k: &mut Canvas, x: i32, cy: i32, on: bool) {
    if on {
        k.pill(x, x + 40, cy - 10, cy + 10, 10.0, ON);
        k.pill(x + 24, x + 36, cy - 6, cy + 6, 6.0, 0xffffff);
    } else {
        k.boxed(x, x + 40, cy - 10, cy + 10, 10.0, MUTED, CARD);
        k.pill(x + 5, x + 15, cy - 5, cy + 5, 5.0, 0xc8c8c8);
    }
}

/// A button ending at `right`, centred on `cy`; returns its box.
unsafe fn button(k: &mut Canvas, right: i32, cy: i32, glyph: Option<char>, s: &str, fill: u32, color: u32) -> RECT {
    let dc = k.dc;
    let gw = glyph.map_or(0, |g| measure(dc, F_SMALL, &g.to_string()) + 8);
    let x0 = right - 24 - gw - measure(dc, F_TEXT, s);
    k.pill(x0, right, cy - 15, cy + 15, 8.0, fill);
    if let Some(g) = glyph { label(dc, F_SMALL, x0 + 12, cy, &g.to_string(), color, false) }
    label(dc, F_TEXT, x0 + 12 + gw, cy, s, color, false);
    RECT { left: x0, top: cy - 15, right, bottom: cy + 15 }
}

unsafe fn paint(p: &mut Prefs) {
    let Some(mut k) = Canvas::new(px(W), px(HT)) else { return };
    let dc = k.dc;
    let s = cfg().clone();
    let accent = s.accent();
    let mut hits = Vec::new();
    let hov = |h: Hit| p.hover == Some(h);
    k.boxed(0, W, 0, HT, 12.0, EDGE, BG);

    // header: title, tabs, close
    label(dc, F_SEARCH, 20, 28, "rbar settings", FG, false);
    let mut x = 20 + measure(dc, F_SEARCH, "rbar settings") + 16;
    let tabs = ["Layout", "General"];
    let tw: Vec<i32> = tabs.iter().map(|t| measure(dc, F_TEXT, t) + 28).collect();
    k.boxed(x, x + 6 + tw[0] + tw[1] + 2, 12, 44, 10.0, LINE, 0x141414);
    x += 3;
    for (i, t) in tabs.iter().enumerate() {
        let h = Hit::Tab(i as u8);
        let fill = if p.tab == i as u8 { 0x2e2e2e } else if hov(h) { 0x222222 } else { 0x141414 };
        k.pill(x, x + tw[i], 15, 41, 7.0, fill);
        label(dc, F_TEXT, x + tw[i] / 2, 28, t, if p.tab == i as u8 { FG } else { MUTED }, true);
        hits.push((RECT { left: x, top: 15, right: x + tw[i], bottom: 41 }, h));
        x += tw[i] + 2;
    }
    if hov(Hit::Close) { k.pill(W - 44, W - 12, 12, 44, 8.0, LINE) }
    label(dc, F_SMALL, W - 28, 28, "\u{E8BB}", ICON, true);
    hits.push((RECT { left: W - 44, top: 12, right: W - 12, bottom: 44 }, Hit::Close));
    k.line(1, W - 1, 56, LINE);

    // footer: status on the left, "Edit settings.json" on the right
    k.line(1, W - 1, FOOT, LINE);
    let cy = FOOT + 27;
    let (g, gc, msg, mc) = if p.drag.is_some() {
        ('\u{E7C2}', accent, "Release to drop \u{B7} Esc to cancel", MUTED)
    } else if let Some(c) = p.clash.as_deref().filter(|_| p.recording) {
        ('\u{E7BA}', RED, c, RED)
    } else if p.recording {
        ('\u{E765}', accent, "Press the new key combination \u{B7} Esc to cancel \u{B7} Backspace turns it off", MUTED)
    } else if settings::broken() {
        ('\u{E7BA}', RED, "settings.json has an error, so the bar keeps its last good settings", RED)
    } else {
        ('\u{E73E}', OK, "Changes save automatically", MUTED)
    };
    label(dc, F_SMALL, 20, cy, &g.to_string(), gc, false);
    cc::label_fit(dc, F_TEXT, 40, W - 200, cy, msg, mc);
    let rc = button(&mut k, W - 12, cy, Some('\u{E70F}'), "Edit settings.json", if hov(Hit::EditFile) { CHIP_HOVER } else { CHIP }, FG);
    hits.push((rc, Hit::EditFile));

    if p.tab == 0 { layout_tab(p, &mut k, &s, &mut hits) } else { general_tab(p, &mut k, &s, &mut hits) }

    // the chip being dragged follows the cursor
    if let Some(d) = &p.drag {
        let (x, y) = (d.x - d.gx, d.y - d.gy);
        k.pill(x + 2, x + d.w + 2, y + 4, y + CHIP_H + 6, 16.0, 0x0a0a0a); // shadow
        chip(&mut k, &d.id, x, y, d.w, 2, accent);
    }

    p.hits = hits;
    k.clip_round(12.0);
    k.present(p.win, p.x, p.y);
}

unsafe fn layout_tab(p: &mut Prefs, k: &mut Canvas, s: &settings::Settings, hits: &mut Vec<(RECT, Hit)>) {
    let dc = k.dc;
    let accent = s.accent();
    let mut lists = zones(s);
    if let Some(d) = &p.drag { for l in &mut lists { l.retain(|id| *id != d.id) } }
    let target = p.drag.as_ref().and_then(|d| d.target);
    p.chips.clear();
    let mut y = 76;
    for (z, list) in lists.iter().enumerate() {
        label(dc, F_TEXT, CARD_X.0, y, ZONES[z], ICON, false);
        let sub = if z == 2 { "not on the bar".to_string() } else { list.len().to_string() };
        label(dc, F_TEXT, CARD_X.0 + measure(dc, F_TEXT, ZONES[z]) + 6, y, &sub, MUTED, false);
        let top = y + 14;

        // chips, with an empty slot where the dragged one would land
        let mut items: Vec<Option<&str>> = list.iter().map(|id| Some(id.as_str())).collect();
        if let Some((tz, ti)) = target {
            if tz == z { items.insert(ti.min(items.len()), None) }
        }
        let drag_w = p.drag.as_ref().map_or(0, |d| d.w);
        let widths: Vec<i32> = items.iter().map(|i| i.map_or(drag_w, |id| chip_w(dc, id))).collect();
        let (pos, bottom) = flow(&widths, CARD_X.0 + 10, CARD_X.1 - 10, top + 10);
        let card_bottom = bottom.max(top + 10 + CHIP_H) + 10;
        let hot = target.is_some_and(|t| t.0 == z);
        match (z, hot) {
            (_, true) => k.boxed(CARD_X.0, CARD_X.1, top, card_bottom, 12.0, accent, mix(accent, BG, 0.08)),
            (2, false) => k.boxed(CARD_X.0, CARD_X.1, top, card_bottom, 12.0, 0x333333, BG),
            _ => k.boxed(CARD_X.0, CARD_X.1, top, card_bottom, 12.0, CARD_EDGE, CARD),
        }
        p.cards[z] = RECT { left: CARD_X.0, top, right: CARD_X.1, bottom: card_bottom };

        let mut idx = 0;
        for (item, ((x, y), w)) in items.iter().zip(pos.into_iter().zip(widths)) {
            let Some(id) = item else {
                k.boxed(x, x + w, y, y + CHIP_H, 16.0, accent, mix(accent, BG, 0.15));
                continue;
            };
            let n = p.chips.len();
            let look = if p.sel.as_deref() == Some(*id) { 2 } else if z == 2 { 3 } else if hov_chip(p, n) { 1 } else { 0 };
            chip(k, id, x, y, w, look, accent);
            let rc = RECT { left: x, top: y, right: x + w, bottom: y + CHIP_H };
            p.chips.push(Chip { zone: z, idx, id: id.to_string(), rc });
            hits.push((rc, Hit::Chip(n)));
            idx += 1;
        }
        if list.is_empty() && !hot {
            let hint = if z == 2 { "Every plugin is on the bar" } else { "Empty \u{B7} drop plugins here" };
            label(dc, F_TEXT, CARD_X.0 + 16, top + 10 + CHIP_H / 2, hint, 0x5a5a5a, false);
        }
        y = card_bottom + 26;
    }
    label(dc, F_SMALL, CARD_X.0, y - 4, "\u{E946}", MUTED, false);
    cc::label_fit(dc, F_TEXT, CARD_X.0 + 20, CARD_X.1, y - 4, "Drag to reorder or move between islands. Drop on Available to hide.", MUTED);

    options_panel(p, k, s, hits);
}

fn hov_chip(p: &Prefs, n: usize) -> bool { p.hover == Some(Hit::Chip(n)) && p.drag.is_none() }

/// A path box: icon, last part of the path, "Change"; the whole path underneath.
unsafe fn path_field(k: &mut Canvas, y: i32, title: &str, path: &str, hot: bool) -> RECT {
    let dc = k.dc;
    let (x0, x1) = (PANEL.0 + 16, PANEL.1 - 16);
    label(dc, F_TEXT11, x0, y, title, MUTED, false);
    k.pill(x0, x1, y + 12, y + 46, 8.0, if hot { CHIP_HOVER } else { CHIP });
    label(dc, F_SMALL, x0 + 12, y + 29, "\u{E838}", ICON, false);
    let name = std::path::Path::new(path).file_name().map_or(path.to_string(), |n| n.to_string_lossy().into_owned());
    cc::label_fit(dc, F_TEXT, x0 + 32, x1 - 70, y + 29, &name, FG);
    k.pill(x1 - 64, x1 - 8, y + 18, y + 40, 6.0, 0x333333);
    label(dc, F_TEXT11, x1 - 36, y + 29, "Change", FG, true);
    cc::label_fit(dc, F_TEXT11, x0, x1, y + 58, path, MUTED);
    RECT { left: x0, top: y + 12, right: x1, bottom: y + 46 }
}

/// The hotkey box: key caps, or "Press keys..." while recording. `problem`: why it doesn't work.
unsafe fn hotkey_field(k: &mut Canvas, y: i32, title: &str, keys: &str, recording: bool, hot: bool, problem: Option<&str>) -> RECT {
    let dc = k.dc;
    let accent = cfg().accent();
    let (x0, x1) = (PANEL.0 + 16, PANEL.1 - 16);
    label(dc, F_TEXT11, x0, y, title, MUTED, false);
    if recording { k.boxed(x0, x1, y + 12, y + 46, 8.0, accent, CHIP) } else { k.pill(x0, x1, y + 12, y + 46, 8.0, if hot { CHIP_HOVER } else { CHIP }) }
    let cy = y + 29;
    if recording {
        label(dc, F_TEXT, x0 + 12, cy, "Press keys\u{2026}", accent, false);
    } else if settings::hotkey(keys).is_none() {
        label(dc, F_TEXT, x0 + 12, cy, "Off", MUTED, false);
    } else {
        let mut x = x0 + 8;
        for (i, key) in keys.split('+').map(str::trim).enumerate() {
            if i > 0 {
                label(dc, F_TEXT11, x + 2, cy, "+", MUTED, false);
                x += 12;
            }
            let w = measure(dc, F_TEXT11, key) + 16;
            k.boxed(x, x + w, cy - 11, cy + 11, 5.0, EDGE, 0x1a1a1a);
            label(dc, F_TEXT11, x + w / 2, cy, key, FG, true);
            x += w + 4;
        }
        let (hint, color) = problem.map_or(("Click to change", MUTED), |p| (p, RED));
        label(dc, F_TEXT11, x1 - 12 - measure(dc, F_TEXT11, hint), cy, hint, color, false);
    }
    RECT { left: x0, top: y + 12, right: x1, bottom: y + 46 }
}

unsafe fn options_panel(p: &Prefs, k: &mut Canvas, s: &settings::Settings, hits: &mut Vec<(RECT, Hit)>) {
    let dc = k.dc;
    let accent = s.accent();
    let (x0, x1, y0, y1) = PANEL;
    k.boxed(x0, x1, y0, y1, 12.0, CARD_EDGE, CARD);
    let Some(id) = p.sel.as_deref() else {
        label(dc, F_TEXT, (x0 + x1) / 2, (y0 + y1) / 2, "Click a plugin to see its options", MUTED, true);
        return;
    };
    let hov = |h: Hit| p.hover == Some(h);
    let (name, glyph) = info(id);
    k.pill(x0 + 16, x0 + 50, y0 + 16, y0 + 50, 9.0, mix(accent, CARD, 0.18));
    label(dc, F_ICON, x0 + 33, y0 + 33, &glyph.to_string(), accent, true);
    label(dc, F_TEXT13, x0 + 60, y0 + 25, &name, FG, false);
    let place = [&s.left, &s.right].iter().enumerate().find_map(|(z, l)| l.iter().position(|p| p == id).map(|i| (z, i, l.len())));
    let sub = match place {
        Some((z, i, n)) => format!("{} \u{B7} {} of {n}", ZONES[z], i + 1),
        None => "Not on the bar".into(),
    };
    label(dc, F_TEXT11, x0 + 60, y0 + 42, &sub, MUTED, false);
    k.line(x0 + 16, x1 - 16, y0 + 66, CHIP);

    let y = y0 + 84;
    let mut row_toggle = |k: &mut Canvas, y: i32, title: &str, on: bool, opt: Opt| {
        label(dc, F_TEXT, x0 + 16, y, title, FG, false);
        toggle(k, x1 - 56, y, on);
        hits.push((RECT { left: x0 + 8, top: y - 16, right: x1 - 8, bottom: y + 16 }, Hit::Opt(opt)));
    };
    match id {
        "clock" => {
            row_toggle(k, y, "24-hour time", s.plugins.clock.h24, Opt::H24);
            row_toggle(k, y + 36, "Show date", s.plugins.clock.date, Opt::Date);
            label(dc, F_TEXT11, x0 + 16, y + 70, "Middle click on the clock flips the date.", MUTED, false);
        }
        "network" => {
            row_toggle(k, y, "Show network name", s.plugins.network.name, Opt::NetName);
            label(dc, F_TEXT11, x0 + 16, y + 34, "Middle click on the icon flips the name.", MUTED, false);
        }
        "wallpaper" => {
            let rc = path_field(k, y, "Wallpaper folder", &s.plugins.wallpaper.dir, hov(Hit::Opt(Opt::Folder)));
            hits.push((rc, Hit::Opt(Opt::Folder)));
            let rc = hotkey_field(k, y + 84, "Picker hotkey", &s.plugins.wallpaper.hotkey, p.recording, hov(Hit::Opt(Opt::Hotkey)), hotkey_problem(s, 1).as_deref());
            hits.push((rc, Hit::Opt(Opt::Hotkey)));
        }
        "launcher" => {
            let rc = hotkey_field(k, y, "Search hotkey", &s.plugins.launcher.hotkey, p.recording, hov(Hit::Opt(Opt::Hotkey)), hotkey_problem(s, 2).as_deref());
            hits.push((rc, Hit::Opt(Opt::Hotkey)));
        }
        "quota" => {
            let rc = path_field(k, y, "Usage script", &s.plugins.quota.script, hov(Hit::Opt(Opt::Script)));
            hits.push((rc, Hit::Opt(Opt::Script)));
        }
        "media" => {
            label(dc, F_TEXT11, x0 + 16, y, "What's playing in any app (Spotify, browsers...).", MUTED, false);
            label(dc, F_TEXT11, x0 + 16, y + 18, "Click: play / pause. Wheel: previous / next.", MUTED, false);
            label(dc, F_TEXT11, x0 + 16, y + 36, "Middle click: the next app that's playing.", MUTED, false);
        }
        "lang" => {
            label(dc, F_TEXT11, x0 + 16, y, "Shows UniKey's V / E mode while UniKey runs,", MUTED, false);
            label(dc, F_TEXT11, x0 + 16, y + 18, "else the focused window's keyboard layout.", MUTED, false);
            label(dc, F_TEXT11, x0 + 16, y + 36, "Click to switch.", MUTED, false);
        }
        _ if id.starts_with("script:") => {
            let sc = s.plugins.scripts.get(&id[7..]).cloned().unwrap_or_default();
            let click = if sc.click.is_empty() { "(runs it again)".to_string() } else { sc.click };
            for (i, (title, value)) in [("Command", sc.cmd), (&*format!("Every {} s; click", sc.every), click)].into_iter().enumerate() {
                let y = y + i as i32 * 50;
                label(dc, F_TEXT11, x0 + 16, y, title, MUTED, false);
                cc::label_fit(dc, F_TEXT, x0 + 16, x1 - 16, y + 20, &value, FG);
            }
            label(dc, F_TEXT11, x0 + 16, y + 104, "Edit scripts in settings.json (General tab).", MUTED, false);
        }
        _ => label(dc, F_TEXT, x0 + 16, y, "No options for this plugin.", MUTED, false),
    }

    let h = Hit::Opt(Opt::AddRemove);
    let (glyph, text, fill, color) = if place.is_some() {
        ('\u{E738}', "Remove from bar", if hov(h) { 0x3a2424 } else { RED_BG }, RED)
    } else {
        ('\u{E710}', "Add to right island", mix(accent, CARD, if hov(h) { 0.3 } else { 0.2 }), FG)
    };
    let cy = y1 - 30;
    k.pill(x0 + 16, x1 - 16, cy - 16, cy + 16, 8.0, fill);
    let tw = measure(dc, F_SMALL, &glyph.to_string()) + 8 + measure(dc, F_TEXT, text);
    let tx = (x0 + x1) / 2 - tw / 2;
    label(dc, F_SMALL, tx, cy, &glyph.to_string(), color, false);
    label(dc, F_TEXT, tx + tw - measure(dc, F_TEXT, text), cy, text, color, false);
    hits.push((RECT { left: x0 + 16, top: cy - 16, right: x1 - 16, bottom: cy + 16 }, h));
}

unsafe fn general_tab(p: &Prefs, k: &mut Canvas, s: &settings::Settings, hits: &mut Vec<(RECT, Hit)>) {
    let dc = k.dc;
    let accent = s.accent();
    let hov = |h: Hit| p.hover == Some(h);
    let (x0, x1) = (20, W - 20);
    let row = |y: i32, title: &str, desc: &str| {
        label(dc, F_TEXT, x0 + 16, y - 8, title, FG, false);
        cc::label_fit(dc, F_TEXT11, x0 + 16, x0 + 470, y + 9, desc, MUTED);
    };

    label(dc, F_TEXT, x0, 76, "Appearance", ICON, false);
    k.boxed(x0, x1, 90, 148, 12.0, CARD_EDGE, CARD);
    row(119, "Accent colour", "Active workspace, search caret, toggles and selection");
    for (i, &c) in SWATCHES.iter().enumerate() {
        let cx = x1 - 26 - (SWATCHES.len() - 1 - i) as i32 * 30;
        if c == accent { k.pill(cx - 13, cx + 13, 106, 132, 13.0, FG); k.pill(cx - 11, cx + 11, 108, 130, 11.0, CARD) }
        else if hov(Hit::Swatch(i)) { k.pill(cx - 13, cx + 13, 106, 132, 13.0, 0x444444); k.pill(cx - 11, cx + 11, 108, 130, 11.0, CARD) }
        k.pill(cx - 9, cx + 9, 110, 128, 9.0, c);
        hits.push((RECT { left: cx - 13, top: 106, right: cx + 13, bottom: 132 }, Hit::Swatch(i)));
    }

    label(dc, F_TEXT, x0, 172, "System", ICON, false);
    k.boxed(x0, x1, 186, 418, 12.0, CARD_EDGE, CARD);
    row(215, "Start with Windows", "Launch rbar when you sign in");
    toggle(k, x1 - 56, 215, startup());
    hits.push((RECT { left: x1 - 64, top: 199, right: x1 - 8, bottom: 231 }, Hit::Startup));
    k.line(x0 + 1, x1 - 1, 244, CARD_EDGE);
    row(273, "Auto-hide", "Slide the bar away until the mouse touches the top of the screen");
    toggle(k, x1 - 56, 273, s.autohide);
    hits.push((RECT { left: x1 - 64, top: 257, right: x1 - 8, bottom: 289 }, Hit::AutoHide));
    k.line(x0 + 1, x1 - 1, 302, CARD_EDGE);
    let file = settings::file().display().to_string();
    row(331, "Settings file", &file);
    let rc = button(k, x1 - 16, 331, Some('\u{E838}'), "Open folder", if hov(Hit::OpenFolder) { CHIP_HOVER } else { CHIP }, FG);
    hits.push((rc, Hit::OpenFolder));
    k.line(x0 + 1, x1 - 1, 360, CARD_EDGE);
    row(389, "Reset everything", "Layout, plugin options and accent go back to the defaults");
    let rc = button(k, x1 - 16, 389, None, "Reset\u{2026}", if hov(Hit::Reset) { 0x3a2424 } else { RED_BG }, RED);
    hits.push((rc, Hit::Reset));
}

// ---------------------------------------------------------------- input

/// Bring the bar (and this window) in line with what was just saved.
unsafe fn saved(p: &mut Prefs) {
    settings_changed();
    paint(p);
}

unsafe fn set_hotkey(p: &mut Prefs, keys: String) {
    let launcher = p.sel.as_deref() == Some("launcher");
    settings::update(|s| if launcher { s.plugins.launcher.hotkey = keys } else { s.plugins.wallpaper.hotkey = keys });
    p.recording = false;
    saved(p);
}

unsafe fn click(p: &mut Prefs, h: Hit) {
    // clicking anything but the hotkey box ends a recording (and gives the bar its hotkeys back)
    if p.recording && h != Hit::Opt(Opt::Hotkey) {
        p.recording = false;
        settings_changed();
    }
    match h {
        Hit::Tab(t) => p.tab = t,
        Hit::Close => return hide(p),
        Hit::EditFile => shell(&settings::file().display().to_string()),
        Hit::OpenFolder => shell(&settings::file().parent().map(|d| d.display().to_string()).unwrap_or_default()),
        Hit::Swatch(i) => {
            settings::update(|s| s.accent = format!("#{:06x}", SWATCHES[i]));
            return saved(p);
        }
        Hit::Startup => set_startup(!startup()),
        Hit::AutoHide => {
            settings::update(|s| s.autohide = !s.autohide);
            return saved(p);
        }
        Hit::Reset => {
            if pick(p.win, &[("Reset all settings to the defaults".into(), false), ("Cancel".into(), false)]) == Some(0) {
                settings::update(|s| *s = settings::Settings::default());
                p.sel = None;
                return saved(p);
            }
        }
        Hit::Chip(_) => {}
        Hit::Opt(o) => {
            let Some(id) = p.sel.clone() else { return };
            match o {
                Opt::H24 => settings::update(|s| s.plugins.clock.h24 = !s.plugins.clock.h24),
                Opt::Date => settings::update(|s| s.plugins.clock.date = !s.plugins.clock.date),
                Opt::NetName => settings::update(|s| s.plugins.network.name = !s.plugins.network.name),
                Opt::Folder | Opt::Script => return ask_path(p.win, o),
                Opt::Hotkey => {
                    (p.recording, p.clash) = (true, None);
                    pause_hotkeys(); // or the current combination would go to the bar, not to us
                    return paint(p);
                }
                Opt::AddRemove => {
                    let on = cfg().has(&id);
                    settings::update(|s| {
                        let (l, r) = (&mut s.left, &mut s.right);
                        if on { move_to(l, r, &id, 2, 0) } else { let n = r.len(); move_to(l, r, &id, 1, n) }
                    });
                }
            }
            return saved(p);
        }
    }
    paint(p);
}

unsafe fn hide(p: &mut Prefs) {
    if p.recording {
        p.recording = false;
        settings_changed(); // re-registers the hotkeys
    }
    (p.drag, p.press) = (None, None);
    let _ = ShowWindow(p.win, SW_HIDE);
}

unsafe fn key(p: &mut Prefs, vk: u32) {
    if p.recording {
        match vk {
            0x1B => {
                p.recording = false;
                settings_changed();
                paint(p);
            }
            0x08 | 0x2E => set_hotkey(p, String::new()), // Backspace / Delete: no hotkey
            _ => {
                let down = |k: VIRTUAL_KEY| GetKeyState(k.0 as i32) < 0;
                if let Some(name) = hotkey_name(down(VK_CONTROL), down(VK_MENU), down(VK_SHIFT), down(VK_LWIN) || down(VK_RWIN), vk) {
                    let taken = clash(&cfg(), p.sel.as_deref() == Some("launcher"), &name); // (no settings lock held below)
                    match taken {
                        Some(other) => {
                            p.clash = Some(format!("{name} is already the {other} hotkey \u{B7} press another"));
                            paint(p);
                        }
                        None => set_hotkey(p, name),
                    }
                }
            }
        }
    } else if vk == 0x1B {
        if p.drag.take().is_some() {
            let _ = ReleaseCapture();
            paint(p);
        } else {
            hide(p);
        }
    }
}

/// Which zone and position a chip dragged to (x, y) would land in, from the last paint.
fn drop_target(p: &Prefs, x: i32, y: i32) -> Option<(usize, usize)> {
    let z = (0..3).find(|&z| {
        let r = p.cards[z];
        x >= r.left - 12 && x < r.right + 12 && y >= r.top - 12 && y < r.bottom + 12
    })?;
    let rects: Vec<RECT> = p.chips.iter().filter(|c| c.zone == z).map(|c| c.rc).collect();
    Some((z, insert_index(&rects, x, y)))
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (sx, sy) = ((lp.0 & 0xffff) as i16 as i32, (lp.0 >> 16 & 0xffff) as i16 as i32); // physical
    let (x, y) = (lg(sx), lg(sy)); // the mouse in the window, logical
    let at = |p: &Prefs, x: i32, y: i32| p.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h);
    match msg {
        // the header drags the window
        WM_NCHITTEST => {
            let r = prefs(|p| { let (x, y) = (lg(sx - p.x), lg(sy - p.y)); (x, y, at(p, x, y).is_some()) }); // screen coords
            if let Some((x, y, on_hit)) = r {
                if y < 56 && x >= 0 && !on_hit { return LRESULT(HTCAPTION as isize) }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_MOVE => { prefs(|p| (p.x, p.y) = (sx, sy)); }
        WM_MOUSEMOVE => {
            prefs(|p| {
                if p.drag.is_some() {
                    let t = drop_target(p, x, y);
                    if let Some(d) = p.drag.as_mut() { (d.x, d.y, d.target) = (x, y, t) }
                    paint(p);
                } else if let Some((n, px, py)) = p.press {
                    if (x - px).abs() + (y - py).abs() > 4 {
                        if let Some(c) = p.chips.get(n) {
                            p.sel = Some(c.id.clone());
                            p.drag = Some(Drag { id: c.id.clone(), w: c.rc.right - c.rc.left, gx: px - c.rc.left, gy: py - c.rc.top, x, y, target: Some((c.zone, c.idx)) });
                        }
                        p.press = None;
                        paint(p);
                    }
                } else if at(p, x, y) != p.hover {
                    p.hover = at(p, x, y);
                    paint(p);
                }
            });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => { prefs(|p| if p.drag.is_none() && p.hover.is_some() { p.hover = None; paint(p) }); }
        // capture taken away mid-drag (Alt+Tab, a popup): cancel it, or the next click anywhere would drop the chip
        WM_CAPTURECHANGED => {
            prefs(|p| {
                p.press = None;
                if p.drag.take().is_some() { paint(p) }
            });
        }
        WM_LBUTTONDOWN => {
            prefs(|p| if let Some(Hit::Chip(n)) = at(p, x, y) {
                p.press = Some((n, x, y));
                SetCapture(h);
            });
        }
        WM_LBUTTONUP => {
            let hit = prefs(|p| {
                if let Some(d) = p.drag.take() {
                    if let Some((z, i)) = d.target {
                        settings::update(|s| move_to(&mut s.left, &mut s.right, &d.id, z, i));
                        settings_changed();
                    }
                    paint(p);
                    None
                } else if let Some((n, ..)) = p.press.take() {
                    p.sel = p.chips.get(n).map(|c| c.id.clone());
                    if p.recording { p.recording = false; settings_changed() }
                    paint(p);
                    None
                } else {
                    at(p, x, y)
                }
            }).flatten();
            let _ = ReleaseCapture(); // after the drop: losing capture cancels a drag (below)
            // menus inside click() need the state unborrowed, so take it out first
            if let Some(hit) = hit {
                if let Some(mut p) = PREFS.with(|s| s.borrow_mut().take()) {
                    LENT.set(true);
                    click(&mut p, hit);
                    LENT.set(false);
                    PREFS.with(|s| *s.borrow_mut() = Some(p));
                }
            }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            if prefs(|p| key(p, wp.0 as u32)).is_none() { return DefWindowProcW(h, msg, wp, lp) }
        }
        WM_SYSCHAR | WM_CHAR => {} // no beeps for the Alt+key combinations we record
        WM_ACTIVATE if wp.0 & 0xffff == 0 => {
            prefs(|p| if p.recording { p.recording = false; settings_changed(); paint(p) });
        }
        WM_PICKED => {
            if let Some((opt, path)) = PICKED.lock().unwrap_or_else(|e| e.into_inner()).take() {
                settings::update(|s| if opt == Opt::Folder { s.plugins.wallpaper.dir = path } else { s.plugins.quota.script = path });
                prefs(|p| saved(p));
            }
        }
        WM_CLOSE => { prefs(|p| hide(p)); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Repaint if open (the settings changed from somewhere else).
pub(crate) unsafe fn refresh() {
    prefs(|p| {
        if !IsWindowVisible(p.win).as_bool() { return }
        if p.sel.as_ref().is_some_and(|id| !all_ids(&cfg()).contains(id)) { p.sel = None }
        paint(p);
    });
}

/// Open the settings window, centred on the screen, or bring it to the front.
pub(crate) unsafe fn open() {
    if LENT.get() { return } // already open, with a menu up
    if PREFS.with(|s| s.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let icon = app_icon().unwrap_or_default();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-settings"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), hIcon: icon, ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_APPWINDOW, w!("rbar-settings"), w!("rbar settings"), WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX, 0, 0, px(W), px(HT), None, None, Some(inst), None) else { return };
        PREFS.with(|s| *s.borrow_mut() = Some(Prefs {
            win, x: 0, y: 0, tab: 0, hover: None, hits: Vec::new(), chips: Vec::new(), cards: [RECT::default(); 3],
            sel: None, press: None, drag: None, recording: false, clash: None,
        }));
    }
    prefs(|p| {
        if !IsWindowVisible(p.win).as_bool() {
            (p.x, p.y) = ((GetSystemMetrics(SM_CXSCREEN) - px(W)) / 2, (GetSystemMetrics(SM_CYSCREEN) - px(HT)) / 2);
            let _ = SetWindowPos(p.win, None, p.x, p.y, px(W), px(HT), SWP_NOACTIVATE | SWP_NOZORDER);
        }
        p.hover = None;
        paint(p);
        let _ = ShowWindow(p.win, SW_SHOW);
        let _ = SetForegroundWindow(p.win);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(l: i32, t: i32, r: i32, b: i32) -> RECT { RECT { left: l, top: t, right: r, bottom: b } }

    #[test]
    fn chips_wrap_into_rows() {
        let (pos, bottom) = flow(&[100, 100, 100], 0, 220, 10);
        assert_eq!(pos, [(0, 10), (108, 10), (0, 50)]);
        assert_eq!(bottom, 82);
        assert_eq!(flow(&[], 0, 220, 10), (vec![], 10));
        assert_eq!(flow(&[500], 0, 220, 10).0, [(0, 10)]); // too wide still gets a row
    }

    #[test]
    fn drop_position_follows_reading_order() {
        // two rows: A B / C
        let rects = [rc(0, 0, 100, 32), rc(108, 0, 208, 32), rc(0, 40, 100, 72)];
        assert_eq!(insert_index(&rects, -5, 16), 0); // before A
        assert_eq!(insert_index(&rects, 60, 16), 1); // past A's middle
        assert_eq!(insert_index(&rects, 300, 16), 2); // end of the first row
        assert_eq!(insert_index(&rects, 10, 56), 2); // start of the second row
        assert_eq!(insert_index(&rects, 90, 56), 3); // after C
        assert_eq!(insert_index(&rects, 10, 200), 3); // below everything
        assert_eq!(insert_index(&[], 10, 10), 0);
    }

    #[test]
    fn moving_plugins_between_islands() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (mut l, mut r) = (ids(&["launcher", "taskbar"]), ids(&["tray", "clock"]));
        move_to(&mut l, &mut r, "clock", 0, 1);
        assert_eq!((&l, &r), (&ids(&["launcher", "clock", "taskbar"]), &ids(&["tray"])));
        move_to(&mut l, &mut r, "launcher", 0, 2); // index counts without the moved chip
        assert_eq!(l, ids(&["clock", "taskbar", "launcher"]));
        move_to(&mut l, &mut r, "taskbar", 2, 0); // off the bar
        assert_eq!((&l, &r), (&ids(&["clock", "launcher"]), &ids(&["tray"])));
        move_to(&mut l, &mut r, "stats", 1, 99); // from Available, past the end
        assert_eq!(r, ids(&["tray", "stats"]));
    }

    #[test]
    fn available_is_every_plugin_off_the_bar() {
        let s = settings::Settings::default();
        assert_eq!(zones(&s)[2], ["stats", "quota"]);
        let mut s2 = s.clone();
        s2.plugins.scripts.insert("weather".into(), Default::default());
        assert_eq!(zones(&s2)[2], ["stats", "quota", "script:weather"]);
        assert_eq!(info("script:weather").0, "weather");
        assert!(PLUGINS.iter().all(|p| s.has(p.0) || matches!(p.0, "stats" | "quota")));
    }

    #[test]
    fn recorded_hotkeys_parse_back() {
        assert_eq!(hotkey_name(false, true, false, false, 0x45).as_deref(), Some("Alt+E"));
        assert_eq!(hotkey_name(true, false, true, false, 0x74).as_deref(), Some("Ctrl+Shift+F5"));
        assert_eq!(hotkey_name(false, false, false, false, 0x71).as_deref(), Some("F2")); // F-keys alone are fine
        assert_eq!(hotkey_name(false, false, false, false, 0x45), None); // a bare letter is not
        assert_eq!(hotkey_name(false, true, false, false, 0x10), None); // Shift as the key
        for name in ["Alt+E", "Ctrl+Shift+F5", "Win+Space", "Alt+3"] {
            let (mods, vk) = settings::hotkey(name).unwrap();
            assert_eq!(hotkey_name(mods & 2 != 0, mods & 1 != 0, mods & 4 != 0, mods & 8 != 0, vk).as_deref(), Some(name));
        }
    }

    #[test]
    fn a_combination_goes_to_one_hotkey() {
        let s = settings::Settings::default(); // search Alt+Space, wallpaper Alt+E
        assert_eq!(clash(&s, true, "Alt+E"), Some("wallpaper picker"));
        assert_eq!(clash(&s, true, "alt + e"), Some("wallpaper picker")); // same keys, other spelling
        assert_eq!(clash(&s, false, "Alt+Space"), Some("search"));
        assert_eq!(clash(&s, true, "Alt+Space"), None); // its own combination again
        assert_eq!(clash(&s, true, "Ctrl+E"), None);
        let mut off = s.clone();
        off.plugins.wallpaper.hotkey.clear();
        assert_eq!(clash(&off, true, ""), None); // both off is no clash
    }

    #[test]
    fn colours_mix() {
        assert_eq!(mix(0xffffff, 0x000000, 0.5), 0x7f7f7f);
        assert_eq!(mix(0x4cc2ff, 0x171717, 1.0), 0x4cc2ff);
    }
}
