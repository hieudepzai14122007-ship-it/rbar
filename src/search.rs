//! The launcher: a floating window near the top of the screen. Empty, it shows the apps used most
//! recently and every app by name; typing filters Start Menu shortcuts and Store apps (names and icons
//! come from the cache apps.rs keeps). Arrows pick, Enter or click launches, Esc or clicking elsewhere
//! closes. When each app was last used, launched from here or not, is kept in
//! %LOCALAPPDATA%\rbar-recent.json.

use super::*;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

const W: i32 = 680;
const TOP: i32 = 56; // the search row
const ROW: i32 = 44;
const PAD: i32 = 6; // around the result list
const ROWS: usize = 7;
const RADIUS: f32 = 14.0;
// with nothing typed: a row of recent apps, then all of them in columns
const RECENT: usize = 8;
const TILE: i32 = 98;
const HEAD: i32 = 36; // a section's title
const COLS: usize = 3;
const LINE: i32 = 40; // a row of the list
const LINES: usize = 7; // rows in view

struct Search {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    apps: Vec<(String, Target)>,
    query: String,
    hits: Vec<usize>, // indexes into apps: matches, best first; with nothing typed the recent ones, then all
    recent: usize, // how many of `hits` are the recent ones; 0 while searching
    scroll: usize, // first row of the list in view
    sel: usize,
    mouse: (i32, i32), // last cursor position seen, to ignore moves Windows makes up when we resize
    icons: HashMap<(String, i32), Option<Vec<u8>>>, // by app and size; None if not cached (yet)
}

/// What a result launches: a Start Menu shortcut, or a packaged (Store) app by its AppUserModelID.
#[derive(Clone, PartialEq, Debug)]
enum Target { Link(PathBuf), Store(String) }

thread_local!(static SEARCH: RefCell<Option<Search>> = const { RefCell::new(None) });

fn search<T>(f: impl FnOnce(&mut Search) -> T) -> Option<T> {
    SEARCH.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

// ---------------------------------------------------------------- recently used

struct Recent {
    used: HashMap<String, i64>, // lowercase app name -> when it was last used
    saved: i64,
    front: String, // taskbar key of the app in front
    links: Vec<apps::Link>,
    store: Vec<apps::App>,
}
thread_local!(static LAST_USED: RefCell<Option<Recent>> = const { RefCell::new(None) });

fn recent<T>(f: impl FnOnce(&mut Recent) -> T) -> T {
    LAST_USED.with(|r| f(r.borrow_mut().get_or_insert_with(|| Recent {
        used: std::fs::read_to_string(recent_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        saved: 0, front: String::new(), links: apps::load_links(), store: apps::load(),
    })))
}

impl Recent {
    fn touch(&mut self, name: &str) {
        // always later than the rest, so two switches within a second keep their order
        let t = self.used.values().max().map_or(0, |m| m + 1).max(now());
        self.used.insert(name.to_lowercase(), t);
    }
    fn save(&mut self) {
        self.saved = now();
        let _ = std::fs::write(recent_file(), serde_json::to_string(&self.used).unwrap_or_default());
    }
}

/// The app with this taskbar key came to the front.
pub(crate) fn used(key: &str) {
    recent(|r| {
        if r.front == key { return }
        r.front = key.into();
        let Some(name) = apps::name_of(key, &r.links, &r.store) else { return };
        r.touch(&name);
        // ponytail: written at most once a minute, so a crash can lose the last minute's order
        if now() - r.saved >= 60 { r.save() }
    })
}

// ---------------------------------------------------------------- index + ranking

/// Every .lnk / .url under both Start Menus, one per name.
// ponytail: rescanned on every open (a few hundred files, ~ms).
pub(crate) fn scan() -> Vec<(String, PathBuf)> {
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

fn all_apps() -> Vec<(String, Target)> {
    let mut all = merge(scan(), apps::load());
    all.sort_by_cached_key(|(n, _)| n.to_lowercase());
    all
}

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

/// Indexes of the apps used most recently, latest first.
fn latest(apps: &[(String, Target)], used: &HashMap<String, i64>) -> Vec<usize> {
    let mut v: Vec<(i64, usize)> = apps.iter().enumerate().filter_map(|(i, (n, _))| Some((*used.get(&n.to_lowercase())?, i))).collect();
    v.sort_by_key(|&(t, _)| std::cmp::Reverse(t));
    v.into_iter().take(RECENT).map(|(_, i)| i).collect()
}

fn refilter(s: &mut Search) {
    (s.sel, s.scroll) = (0, 0);
    recent(|r| {
        if s.query.trim().is_empty() {
            s.hits = latest(&s.apps, &r.used);
            s.recent = s.hits.len();
            s.hits.extend(0..s.apps.len());
            return;
        }
        let mut hits: Vec<(u32, usize)> = s.apps.iter().enumerate().filter_map(|(i, (n, _))| Some((score(n, &s.query)?, i))).collect();
        hits.sort_by_key(|&(sc, i)| {
            let name = &s.apps[i].0;
            rank(sc, r.used.get(&name.to_lowercase()).copied().unwrap_or(0), name.len())
        });
        s.hits = hits.into_iter().take(ROWS).map(|(_, i)| i).collect();
        s.recent = 0;
    })
}

// ---------------------------------------------------------------- layout

fn home(s: &Search) -> bool { s.query.trim().is_empty() }

/// Top of the list of all apps, under the search row and the recent apps if there are any.
fn list_top(recent: usize) -> i32 { TOP + 1 + HEAD + if recent == 0 { 0 } else { TILE + 12 + 1 + HEAD } }

/// Where app `i` of the empty launcher is: left, right, top, bottom. None if scrolled out of view.
fn cell(i: usize, recent: usize, scroll: usize) -> Option<(i32, i32, i32, i32)> {
    let across = |k: usize, n: usize| PAD + (W - 2 * PAD) * k as i32 / n as i32;
    if i < recent {
        let y = TOP + 1 + HEAD;
        return Some((across(i, RECENT), across(i + 1, RECENT), y, y + TILE));
    }
    let (row, col) = ((i - recent) / COLS, (i - recent) % COLS);
    let y = list_top(recent) + row.checked_sub(scroll).filter(|r| *r < LINES)? as i32 * LINE;
    Some((across(col, COLS), across(col + 1, COLS), y, y + LINE))
}

/// The selection after an arrow key in the empty launcher: `n` items, the first `recent` in one row.
fn step(key: VIRTUAL_KEY, i: usize, recent: usize, n: usize) -> usize {
    match key {
        VK_LEFT => i.saturating_sub(1),
        VK_RIGHT => (i + 1).min(n.saturating_sub(1)),
        VK_DOWN if i < recent => if recent < n { (recent + i * COLS / RECENT).min(n - 1) } else { i },
        VK_DOWN => if i + COLS < n { i + COLS } else { i },
        VK_UP if i < recent => i,
        VK_UP if i < recent + COLS => if recent == 0 { i } else { (((i - recent) * 2 + 1) * RECENT / (2 * COLS)).min(recent - 1) },
        VK_UP => i - COLS,
        _ => i,
    }
}

fn list_rows(s: &Search) -> usize { (s.hits.len() - s.recent).div_ceil(COLS) }
fn max_scroll(s: &Search) -> usize { list_rows(s).saturating_sub(LINES) }

/// Scroll the list just enough to show the selected app.
fn reveal(s: &mut Search) {
    if let Some(row) = s.sel.checked_sub(s.recent).map(|i| i / COLS) { s.scroll = s.scroll.clamp((row + 1).saturating_sub(LINES), row) }
}

fn height(s: &Search) -> i32 {
    if home(s) { return list_top(s.recent) + LINES as i32 * LINE + PAD }
    if s.hits.is_empty() { TOP } else { TOP + 1 + 2 * PAD + ROW * s.hits.len() as i32 }
}

fn item_at(s: &Search, x: i32, y: i32) -> Option<usize> {
    if home(s) {
        return (0..s.hits.len()).find(|&i| cell(i, s.recent, s.scroll).is_some_and(|(x0, x1, y0, y1)| (x0..x1).contains(&x) && (y0..y1).contains(&y)));
    }
    let y0 = TOP + 1 + PAD;
    let r = (y - y0).div_euclid(ROW);
    (y >= y0 && (r as usize) < s.hits.len()).then_some(r as usize)
}

// ---------------------------------------------------------------- drawing

/// Draw an app's icon, `size` square.
unsafe fn icon(k: &mut Canvas, s: &mut Search, app: usize, x: i32, y: i32, size: i32) {
    let id = match &s.apps[app].1 { Target::Link(p) => p.to_string_lossy().into_owned(), Target::Store(id) => id.clone() };
    match s.icons.entry((id, size)).or_insert_with_key(|(id, size)| apps::image(id, *size)) {
        Some(img) => k.image(x, y, size, img),
        None => k.pill(x + 2, x + size - 2, y + 2, y + size - 2, 6.0, 0x2e2e2e), // just installed: cached in a moment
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

/// An app's name under its icon: centred, on up to two lines.
unsafe fn tile_name(dc: HDC, x0: i32, x1: i32, y: i32, name: &str) {
    SelectObject(dc, font(F_TILE).into());
    SetTextColor(dc, cref(FG));
    let mut rc = RECT { left: px(x0), top: px(y), right: px(x1), bottom: px(y + 32) };
    DrawTextW(dc, &mut name.encode_utf16().collect::<Vec<u16>>(), &mut rc, DT_CENTER | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX | DT_END_ELLIPSIS);
}

/// The launcher with nothing typed: recent apps, then all of them.
unsafe fn paint_home(k: &mut Canvas, s: &mut Search) {
    let top = list_top(s.recent);
    if s.recent > 0 {
        label(k.dc, F_TEXT, 18, TOP + 1 + 21, "Recent", MUTED, false);
        k.line(18, W - 18, top - HEAD - 1, 0x2e2e2e);
    }
    label(k.dc, F_TEXT, 18, top - 15, "All apps", MUTED, false);
    for i in 0..s.hits.len() {
        let Some((x0, x1, y0, y1)) = cell(i, s.recent, s.scroll) else { continue };
        if i == s.sel { k.pill(x0, x1, y0, y1, 8.0, POPUP_HOVER) }
        let app = s.hits[i];
        if i < s.recent {
            icon(k, s, app, (x0 + x1) / 2 - 20, y0 + 10, 40);
            tile_name(k.dc, x0 + 4, x1 - 4, y0 + 58, &s.apps[app].0);
        } else {
            icon(k, s, app, x0 + 10, y0 + 8, 24);
            cc::label_fit(k.dc, F_LIST, x0 + 46, x1 - 8, y0 + LINE / 2, &s.apps[app].0, FG);
        }
    }
    // ponytail: shows the position only; drag it if the wheel and typing turn out not to be enough
    let (rows, view) = (list_rows(s) as i32, LINES as i32);
    if rows > view {
        let (h, len) = (view * LINE, (view * LINE * view / rows).max(24));
        let y = top + (h - len) * s.scroll as i32 / (rows - view);
        k.pill(W - 5, W - 2, y, y + len, 1.5, 0x4a4a4a);
    }
}

unsafe fn paint(s: &mut Search) {
    let h = height(s);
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

    if home(s) {
        k.line(0, W, TOP, POPUP_EDGE);
        paint_home(&mut k, s);
    } else if !s.hits.is_empty() {
        // results: icon, name over folder; the selected row gets a pill
        k.line(0, W, TOP, POPUP_EDGE);
        for (r, i) in s.hits.clone().into_iter().enumerate() {
            let y = TOP + 1 + PAD + r as i32 * ROW;
            if r == s.sel { k.pill(PAD, W - PAD, y, y + ROW, 8.0, POPUP_HOVER) }
            let target = s.apps[i].1.clone();
            icon(&mut k, s, i, PAD + 10, y + 6, 32);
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
    recent(|r| { r.touch(&s.apps[i].0); r.save() });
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

static WHEEL: AtomicIsize = AtomicIsize::new(0); // wheel movement not yet scrolled, 60 to a row

/// Scroll the list of all apps by `rows`; what ends up under the mouse is selected.
fn scroll(rows: i32) {
    search(|s| {
        let to = (s.scroll as i32 + rows).clamp(0, max_scroll(s) as i32) as usize;
        if !home(s) || to == s.scroll { return }
        s.scroll = to;
        let first = s.recent + to * COLS;
        s.sel = item_at(s, s.mouse.0, s.mouse.1).unwrap_or(s.sel.clamp(first, (first + LINES * COLS - 1).min(s.hits.len() - 1)));
        unsafe { paint(s) }
    });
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
                k @ (VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT) if search(|s| home(s)) == Some(true) => {
                    search(|s| { s.sel = step(k, s.sel, s.recent, s.hits.len()); reveal(s); paint(s) });
                }
                k @ (VK_PRIOR | VK_NEXT) => scroll(if k == VK_NEXT { LINES as i32 } else { -(LINES as i32) }),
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
                if let Some(r) = item_at(s, x, y).filter(|&r| r != s.sel) {
                    s.sel = r;
                    paint(s);
                }
            });
        }
        WM_LBUTTONUP => {
            search(|s| if let Some(r) = item_at(s, x, y) {
                s.sel = r;
                launch(s);
            });
        }
        WM_MOUSEWHEEL => {
            // ponytail: whole rows per notch; a touchpad's finer steps are added up in WHEEL
            let turned = WHEEL.fetch_add((wp.0 >> 16) as i16 as isize, Relaxed) + (wp.0 >> 16) as i16 as isize;
            let rows = turned / 60;
            WHEEL.fetch_sub(rows * 60, Relaxed);
            if rows != 0 { scroll(-rows as i32) }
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
        SEARCH.with(|s| *s.borrow_mut() = Some(Search {
            win, x: 0, y: 0, apps: Vec::new(), query: String::new(), hits: Vec::new(), recent: 0, scroll: 0, sel: 0, mouse: (0, 0), icons: HashMap::new(),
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
        // apps installed since come back with WM_APPS; look right away if there's a shortcut we don't know
        let known = recent(|r| s.apps.iter().all(|(_, t)| !matches!(t, Target::Link(p) if !r.links.iter().any(|l| l.path == *p))));
        apps::refresh(Duration::from_secs(if known { 600 } else { 10 }));
        s.query.clear();
        refilter(s);
        paint(s);
        let _ = ShowWindow(s.win, SW_SHOW);
        let _ = SetForegroundWindow(s.win); // typing, and closing when clicking elsewhere
    });
}

/// The apps cache was rewritten: re-read it, and if the launcher is open keep the selection.
pub(crate) fn apps_changed() {
    recent(|r| (r.links, r.store) = (apps::load_links(), apps::load()));
    search(|s| unsafe {
        s.icons.clear(); // read again as they are drawn
        if !IsWindowVisible(s.win).as_bool() { return }
        let apps = all_apps();
        if apps != s.apps {
            let (sel, scroll) = (s.sel, s.scroll);
            let picked = s.hits.get(sel).map(|&i| s.apps[i].0.clone());
            s.apps = apps;
            refilter(s);
            if home(s) { (s.sel, s.scroll) = (sel.min(s.hits.len().saturating_sub(1)), scroll.min(max_scroll(s))) }
            else if let Some(r) = picked.and_then(|n| s.hits.iter().position(|&i| s.apps[i].0 == n)) { s.sel = r }
        }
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

    #[test]
    fn latest_first() {
        let apps: Vec<_> = ["Brave", "Code", "Steam"].map(|n| (n.to_string(), Target::Store(n.into()))).into();
        let used = [("steam", 5), ("brave", 9), ("gone", 7)].map(|(n, t)| (n.to_string(), t)).into();
        assert_eq!(latest(&apps, &used), [0, 2]); // uninstalled and never used apps are left out
        let mut r = Recent { used, saved: 0, front: String::new(), links: vec![], store: vec![] };
        r.used.insert("steam".into(), i64::MAX - 5); // a clock that was ahead
        r.touch("Code");
        assert_eq!(latest(&apps, &r.used), [1, 2, 0]);
    }

    #[test]
    fn arrows_and_cells_agree() {
        for (recent, n) in [(0, 40), (3, 43), (8, 48), (8, 8), (8, 9)] {
            for i in 0..n {
                let at = |i: usize| cell(i, recent, (i.max(recent) - recent) / COLS).unwrap();
                for k in [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN] { assert!(step(k, i, recent, n) < n) }
                let (up, down) = (step(VK_UP, i, recent, n), step(VK_DOWN, i, recent, n));
                assert!(up <= i && down >= i);
                // up or down lands on a neighbour that overlaps sideways (or the last one, in a short row)
                for j in [up, down] { assert!(j == n - 1 || j + 1 == recent || (at(i).0 < at(j).1 && at(j).0 < at(i).1), "{recent}/{n}: {i} -> {j}") }
            }
        }
        assert_eq!(cell(8, 8, 1), None); // scrolled out above
        assert_eq!(cell(8 + LINES * COLS, 8, 0), None); // and below
        assert_eq!(cell(7, 8, 5).unwrap().1, W - PAD); // recent apps stay put and fill the row
    }
}
