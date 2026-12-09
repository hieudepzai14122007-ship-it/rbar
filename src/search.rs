//! Spotlight-style app search: a floating bar near the top of the screen. Type to filter Start Menu
//! shortcuts and Store apps (from the cache apps.rs keeps); Up / Down pick, Enter or click launches,
//! Esc or clicking elsewhere closes. Apps launched from here rank first the next time they match
//! (kept in %LOCALAPPDATA%\rbar-recent.json).

use super::*;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc,
};

const W: i32 = 680;
const TOP: i32 = 56; // the search row
const ROW: i32 = 44;
const PAD: i32 = 6; // around the result list
const ROWS: usize = 7;
const RADIUS: f32 = 14.0;

struct Search {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    apps: Vec<(String, Target)>,
    query: String,
    hits: Vec<usize>, // indexes into apps, best first
    sel: usize,
    mouse: (i32, i32), // last cursor position seen, to ignore moves Windows makes up when we resize
    icons: HashMap<PathBuf, Option<HICON>>, // None while the loader thread fetches it
    ask: mpsc::Sender<PathBuf>,
    got: mpsc::Receiver<(PathBuf, isize)>,
    recent: HashMap<String, i64>, // lowercase app name -> when it was last launched from here
}

/// What a result launches: a Start Menu shortcut, or a packaged (Store) app by its AppUserModelID.
#[derive(Clone, PartialEq, Debug)]
enum Target { Link(PathBuf), Store(String) }

const WM_ICON: u32 = WM_APP + 20; // the loader thread has an icon ready

thread_local!(static SEARCH: RefCell<Option<Search>> = const { RefCell::new(None) });

fn search<T>(f: impl FnOnce(&mut Search) -> T) -> Option<T> {
    SEARCH.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

// ---------------------------------------------------------------- index + ranking

/// Every .lnk / .url under both Start Menus, one per name.
// ponytail: rescanned on every open (a few hundred files, ~ms).
fn scan() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<PathBuf> = ["ProgramData", "APPDATA"].iter()
        .filter_map(|v| std::env::var(v).ok())
        .map(|r| PathBuf::from(r).join(r"Microsoft\Windows\Start Menu\Programs"))
        .collect();
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) { dirs.push(p); continue }
            let ext = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
            if !matches!(ext.as_deref(), Some("lnk" | "url")) { continue }
            let Some(name) = p.file_stem().and_then(|n| n.to_str()).map(String::from) else { continue };
            let key = name.to_lowercase();
            if !key.contains("uninstall") && seen.insert(key) { out.push((name, p)) }
        }
    }
    out
}

/// Shortcuts plus the cached Store apps, one entry per (case-insensitive) name: a shortcut wins over
/// a Store app of the same name (it launches the same thing, and its icon is already loading).
fn merge(links: Vec<(String, PathBuf)>, store: Vec<apps::App>) -> Vec<(String, Target)> {
    let mut seen: HashSet<String> = links.iter().map(|(n, _)| n.to_lowercase()).collect();
    let mut out: Vec<(String, Target)> = links.into_iter().map(|(n, p)| (n, Target::Link(p))).collect();
    out.extend(store.into_iter().filter(|a| seen.insert(a.name.to_lowercase())).map(|a| (a.name, Target::Store(a.aumid))));
    out
}

fn all_apps() -> Vec<(String, Target)> { merge(scan(), apps::load()) }

/// How well `name` matches `q`, higher is better: prefix 4, a word's start 3, initials 2
/// ("vsc" for Visual Studio Code), anywhere 1.
fn score(name: &str, q: &str) -> Option<u32> {
    let (n, q) = (name.to_lowercase(), q.trim().to_lowercase());
    if q.is_empty() { return None }
    let words: Vec<&str> = n.split([' ', '-', '_', '.']).filter(|w| !w.is_empty()).collect();
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if n.starts_with(&q) { Some(4) }
    else if words.iter().any(|w| w.starts_with(&q)) { Some(3) }
    else if initials.starts_with(&q) { Some(2) }
    else if n.contains(&q) { Some(1) }
    else { None }
}

/// Sort key for a match, smallest first. Among real matches (prefix, word start, initials) the app
/// launched most recently wins; text found mid-word stays below them however recent. Then match
/// quality, then the shorter name.
fn rank(score: u32, last_used: i64, name_len: usize) -> impl Ord {
    use std::cmp::Reverse;
    (Reverse(score >= 2), Reverse(last_used), Reverse(score), name_len)
}

fn recent_file() -> String { std::env::var("LOCALAPPDATA").unwrap_or_default() + r"\rbar-recent.json" }

fn load_recent() -> HashMap<String, i64> {
    std::fs::read_to_string(recent_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn refilter(s: &mut Search) {
    let mut hits: Vec<(u32, usize)> = s.apps.iter().enumerate().filter_map(|(i, (n, _))| Some((score(n, &s.query)?, i))).collect();
    hits.sort_by_key(|&(sc, i)| {
        let name = &s.apps[i].0;
        rank(sc, s.recent.get(&name.to_lowercase()).copied().unwrap_or(0), name.len())
    });
    s.hits = hits.into_iter().take(ROWS).map(|(_, i)| i).collect();
    s.sel = 0;
}

// ---------------------------------------------------------------- drawing

/// The shell's icon for a shortcut, taken from the system image list: SHGFI_ICON would stamp the
/// shortcut arrow on it. Slow (~60 ms cold, it resolves the link), so only on the loader thread.
unsafe fn shell_icon(p: &Path) -> HICON {
    use windows::Win32::UI::Controls::{ImageList_GetIcon, HIMAGELIST, ILD_NORMAL};
    let mut fi = SHFILEINFOW::default();
    let list = SHGetFileInfoW(PCWSTR(wide(&p.to_string_lossy()).as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut fi), size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_LARGEICON);
    if list == 0 { return HICON::default() }
    ImageList_GetIcon(HIMAGELIST(list as isize), fi.iIcon, ILD_NORMAL)
}

/// Thread that turns shortcut paths into icons and pokes `win` as each one is ready.
fn icon_loader(win: HWND) -> (mpsc::Sender<PathBuf>, mpsc::Receiver<(PathBuf, isize)>) {
    let (ask, asked) = mpsc::channel::<PathBuf>();
    let (give, got) = mpsc::channel();
    let win = win.0 as isize;
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        for p in asked {
            let icon = shell_icon(&p).0 as isize;
            if give.send((p, icon)).is_err() { return }
            let _ = PostMessageW(Some(HWND(win as *mut c_void)), WM_ICON, WPARAM(0), LPARAM(0));
        }
    });
    (ask, got)
}

/// The icon for a row if it is loaded; otherwise ask the loader for it once. Store apps' icons
/// come ready-made from the cache.
// ponytail: icons are never freed (one per app ever shown); clear the cache on close if that grows.
fn icon_for(s: &mut Search, t: &Target) -> Option<HICON> {
    let p = match t { Target::Link(p) => p, Target::Store(id) => return apps::icon(id) };
    match s.icons.get(p) {
        Some(icon) => *icon,
        None => {
            s.icons.insert(p.to_path_buf(), None);
            let _ = s.ask.send(p.to_path_buf());
            None
        }
    }
}

/// The Start Menu folder a shortcut sits in, as its subtitle.
fn folder(t: &Target) -> String {
    let Target::Link(p) = t else { return "App".into() };
    match p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy()) {
        Some(n) if n != "Programs" => n.into_owned(),
        _ => "Application".into(),
    }
}

fn height(rows: usize) -> i32 { if rows == 0 { TOP } else { TOP + 1 + 2 * PAD + ROW * rows as i32 } }

fn row_at(s: &Search, y: i32) -> Option<usize> {
    let y0 = TOP + 1 + PAD;
    let r = (y - y0).div_euclid(ROW);
    (y >= y0 && (r as usize) < s.hits.len()).then_some(r as usize)
}

unsafe fn paint(s: &mut Search) {
    let h = height(s.hits.len());
    let Some(mut k) = Canvas::new(px(W), px(h)) else { return };
    let dc = k.dc;
    k.boxed(0, W, 0, h, RADIUS, POPUP_EDGE, POPUP_BG);

    // search row: magnifier, query (its tail kept in view) or placeholder, caret
    let (cy, x0, right) = (TOP / 2, 52, W - 20);
    label(dc, F_ICON, 20, cy, "\u{E721}", MUTED, false);
    let mut shown = s.query.as_str();
    while text(dc, font(F_SEARCH), 0, shown, 0, false) > right - x0 - 4 {
        let mut c = shown.chars();
        c.next();
        shown = c.as_str();
    }
    let tw = if shown.is_empty() { 0 } else { text(dc, font(F_SEARCH), 0, shown, 0, false) };
    if s.query.is_empty() { cc::label_fit(dc, F_SEARCH, x0 + 4, right, cy, "Search apps", MUTED) }
    else { cc::label_fit(dc, F_SEARCH, x0, right, cy, shown, FG) }
    k.pill(x0 + tw + 1, x0 + tw + 3, cy - 12, cy + 12, 1.0, cfg().accent());

    // results: icon, name over folder; the selected row gets a pill
    if !s.hits.is_empty() {
        k.line(0, W, TOP, POPUP_EDGE);
        for (r, i) in s.hits.clone().into_iter().enumerate() {
            let y = TOP + 1 + PAD + r as i32 * ROW;
            if r == s.sel { k.pill(PAD, W - PAD, y, y + ROW, 8.0, POPUP_HOVER) }
            let target = s.apps[i].1.clone();
            // the shell's large icons and the Store apps cache both come at px(32): sharp at any scale
            if let Some(icon) = icon_for(s, &target) { k.draw_icon(PAD + 10, y + 6, icon, 32) }
            cc::label_fit(dc, F_TEXT13, PAD + 54, W - PAD - 12, y + 15, &s.apps[i].0, FG);
            cc::label_fit(dc, F_TEXT11, PAD + 54, W - PAD - 12, y + 31, &folder(&target), MUTED);
        }
    }
    k.clip_round(RADIUS);
    k.present(s.win, s.x, s.y);
}

// ---------------------------------------------------------------- input

unsafe fn hide(s: &Search) { let _ = ShowWindow(s.win, SW_HIDE); }

unsafe fn launch(s: &mut Search) {
    let Some(&i) = s.hits.get(s.sel) else { return };
    let _ = AllowSetForegroundWindow(ASFW_ANY); // we are in front; let the app take over
    match &s.apps[i].1 {
        Target::Link(p) => shell(&p.to_string_lossy()),
        Target::Store(id) => shell(&format!("shell:AppsFolder\\{id}")),
    }
    s.recent.insert(s.apps[i].0.to_lowercase(), now());
    let _ = std::fs::write(recent_file(), serde_json::to_string(&s.recent).unwrap_or_default());
    hide(s); // after launching: hiding first hands the foreground to whatever was behind us
}

/// First line of the clipboard's text.
unsafe fn clipboard() -> Option<String> {
    use windows::Win32::System::{DataExchange::*, Memory::*};
    OpenClipboard(None).ok()?;
    let text = GetClipboardData(13).ok().and_then(|h| { // CF_UNICODETEXT
        let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
        if p.is_null() { return None }
        let n = (0..).take_while(|&i| *p.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        let _ = GlobalUnlock(HGLOBAL(h.0));
        Some(s)
    });
    let _ = CloseClipboard();
    text.map(|t| t.lines().next().unwrap_or("").to_string())
}

// ponytail: plain WM_CHAR typing, no IME composition window (CJK input methods won't work).
unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = lg_xy(lp); // the mouse in the window, logical
    let edit = |f: &dyn Fn(&mut String)| { search(|s| { f(&mut s.query); refilter(s); paint(s) }); };
    match msg {
        // control characters (Enter, Esc, Backspace, Ctrl+Backspace's 0x7f, Ctrl+V's 0x16) are keys below
        WM_CHAR => {
            if let Some(c) = char::from_u32(wp.0 as u32).filter(|c| !c.is_control()) { edit(&|q| q.push(c)) }
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            match VIRTUAL_KEY(wp.0 as u16) {
                VK_ESCAPE => { search(|s| hide(s)); }
                VK_RETURN => { search(|s| launch(s)); }
                VK_UP => { search(|s| { s.sel = s.sel.saturating_sub(1); paint(s) }); }
                VK_DOWN => { search(|s| { s.sel = (s.sel + 1).min(s.hits.len().saturating_sub(1)); paint(s) }); }
                VK_BACK if ctrl => edit(&|q| { let n = q.trim_end().trim_end_matches(|c: char| !c.is_whitespace()).len(); q.truncate(n) }),
                VK_BACK => edit(&|q| { q.pop(); }),
                VK_V if ctrl => {
                    if let Some(t) = clipboard() { edit(&|q| q.extend(t.chars().filter(|c| !c.is_control()))) }
                }
                _ => {}
            }
        }
        WM_MOUSEMOVE => {
            search(|s| {
                if s.mouse == (x, y) { return }
                s.mouse = (x, y);
                if let Some(r) = row_at(s, y).filter(|&r| r != s.sel) {
                    s.sel = r;
                    paint(s);
                }
            });
        }
        WM_LBUTTONUP => {
            search(|s| if let Some(r) = row_at(s, y) {
                s.sel = r;
                launch(s);
            });
        }
        WM_ICON => {
            search(|s| {
                while let Ok((p, icon)) = s.got.try_recv() { s.icons.insert(p, Some(HICON(icon as *mut c_void))); }
                if IsWindowVisible(s.win).as_bool() { paint(s) }
            });
        }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { let _ = ShowWindow(h, SW_HIDE); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Open the search bar on the monitor under the cursor, or close it if open.
pub(crate) unsafe fn toggle() {
    if SEARCH.with(|s| s.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-search"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-search"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
        let (ask, got) = icon_loader(win);
        SEARCH.with(|s| *s.borrow_mut() = Some(Search {
            win, x: 0, y: 0, apps: Vec::new(), query: String::new(), hits: Vec::new(), sel: 0, mouse: (0, 0), icons: HashMap::new(), ask, got, recent: load_recent(),
        }));
    }
    search(|s| {
        if IsWindowVisible(s.win).as_bool() { return hide(s) }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..zeroed() };
        let _ = GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTOPRIMARY), &mut mi);
        let m = mi.rcMonitor;
        (s.x, s.y) = ((m.left + m.right - px(W)) / 2, m.top + (m.bottom - m.top) * 22 / 100);
        s.mouse = (lg(p.x - s.x), lg(p.y - s.y));
        s.apps = all_apps();
        apps::refresh(Duration::from_secs(600)); // a Store app installed since: back with WM_APPS
        s.query.clear();
        refilter(s);
        paint(s);
        let _ = ShowWindow(s.win, SW_SHOW);
        let _ = SetForegroundWindow(s.win); // typing, and closing when clicking elsewhere
    });
}

/// The Store apps cache was rewritten: if the search is open, re-read it and keep the selection.
pub(crate) fn apps_changed() {
    search(|s| unsafe {
        if !IsWindowVisible(s.win).as_bool() { return }
        let apps = all_apps();
        if apps == s.apps { return }
        let picked = s.hits.get(s.sel).map(|&i| s.apps[i].0.clone());
        s.apps = apps;
        refilter(s);
        if let Some(r) = picked.and_then(|n| s.hits.iter().position(|&i| s.apps[i].0 == n)) { s.sel = r }
        paint(s);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking() {
        assert!(score("Code", "co") > score("VS Code", "co")); // prefix beats a word's start
        assert!(score("VS Code", "co") > score("Visual Studio Code", "vsc")); // word start beats initials
        assert!(score("Visual Studio Code", "vsc") > score("Discord", "sco")); // initials beat anywhere
        assert!(score("Discord", "SCO").is_some()); // case-insensitive
        assert_eq!(score("Discord", "xyz"), None);
        assert_eq!(score("Discord", " "), None);
    }

    #[test]
    fn shortcuts_win_over_store_apps() {
        let store = |name: &str, aumid: &str| apps::App { name: name.into(), aumid: aumid.into(), icon: String::new() };
        let links = vec![("Spotify".to_string(), PathBuf::from(r"C:\sm\Spotify.lnk")), ("Code".to_string(), PathBuf::from(r"C:\sm\Code.lnk"))];
        let got = merge(links, vec![store("spotify", "Spotify_x!Spotify"), store("Calculator", "Calc_y!App"), store("CALCULATOR", "Calc_z!App")]);
        assert_eq!(got, vec![
            ("Spotify".to_string(), Target::Link(PathBuf::from(r"C:\sm\Spotify.lnk"))),
            ("Code".to_string(), Target::Link(PathBuf::from(r"C:\sm\Code.lnk"))),
            ("Calculator".to_string(), Target::Store("Calc_y!App".into())),
        ]);
        assert_eq!(folder(&got[2].1), "App");
    }

    #[test]
    fn recent_apps_rank_first() {
        // "code": CodeMeter is a prefix match, Visual Studio Code a word match launched yesterday
        assert!(rank(3, 1_000, 18) < rank(4, 0, 19));
        assert!(rank(3, 2_000, 18) < rank(4, 1_000, 19)); // the more recent of two launched apps
        assert!(rank(1, 1_000, 7) > rank(2, 0, 18)); // a mid-word match stays below, however recent
        assert!(rank(4, 0, 19) < rank(3, 0, 18)); // never launched: match quality as before
        assert!(rank(4, 0, 9) < rank(4, 0, 19)); // then the shorter name
    }
}
