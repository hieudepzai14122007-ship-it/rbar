//! Apps' names and icons. A short-lived `rbar --apps` lists the Store (packaged) apps, which have no
//! Start Menu shortcut, from shell:AppsFolder, looks up what each shortcut runs, and caches all of it
//! with 40 px icons (scaled with the display) in %LOCALAPPDATA%\rbar\apps\, so the shell's folder and
//! imaging machinery never loads into the bar. The bar only reads that cache.

use super::*;
use serde::Serialize;
use std::{collections::{HashMap, HashSet}, path::PathBuf};
use windows::Win32::{Foundation::PROPERTYKEY, System::Com::StructuredStorage::{PropVariantClear, PropVariantToBSTR}, UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow}};

pub(crate) const WM_APPS: u32 = WM_APP + 8; // posted to the bar when `rbar --apps` has rewritten the cache
const SIZE_PX: i32 = 40; // logical: the cache holds px(SIZE_PX) square icons, the largest the launcher draws
// System.AppUserModel.ID (propkey.h), here rather than pulling in the EnhancedStorage bindings for one key
const PKEY_APP_ID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

/// One packaged app in the index. `icon` is its icon's file name in the cache folder, empty if none.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub(crate) struct App { pub name: String, pub aumid: String, pub icon: String }

/// What a Start Menu shortcut runs: its exe (empty for anything else) and whether it passes arguments.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub(crate) struct Link { pub name: String, pub path: PathBuf, pub exe: String, pub args: bool }

fn dir() -> PathBuf { PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join(r"rbar\apps") }
fn index() -> PathBuf { dir().join("apps.json") }
fn links_index() -> PathBuf { dir().join("links.json") }

/// An item's parsing name inside shell:AppsFolder is a packaged app's AppUserModelID ("Family_hash!App");
/// desktop apps there are paths (found through their .lnk anyway) or AUMIDs without the '!'.
fn is_aumid(s: &str) -> bool {
    s.split_once('!').is_some_and(|(pkg, app)| !pkg.is_empty() && !app.is_empty()) && !s.contains(['\\', '/'])
}

/// Icon file name for an AUMID or a shortcut's path: FNV-1a of it lowercased, stable across runs and Rust versions.
fn icon_file(id: &str) -> String {
    let h = id.to_lowercase().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    format!("{h:016x}.bgra")
}

fn to_json(apps: &[App]) -> String { serde_json::to_string(apps).unwrap_or_default() }
fn from_json(s: &str) -> Vec<App> { serde_json::from_str(s).unwrap_or_default() }

/// The cached index; empty until the first `rbar --apps` has finished.
pub(crate) fn load() -> Vec<App> { std::fs::read_to_string(index()).map(|s| from_json(&s)).unwrap_or_default() }

pub(crate) fn load_links() -> Vec<Link> {
    std::fs::read_to_string(links_index()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// The Start Menu name of the app behind a taskbar key (task_key in main.rs), if it has one.
pub(crate) fn name_of(key: &str, links: &[Link], store: &[App]) -> Option<String> {
    let key = key.to_lowercase();
    let store_app = |id: &str| store.iter().find(|a| a.aumid.to_lowercase().starts_with(id)).map(|a| a.name.clone());
    if let Some(id) = key.strip_prefix("app:") { return store_app(id) }
    // packaged desktop apps run from ...\WindowsApps\Name_version_arch__hash\ and are "Name_hash!App"
    if let Some(pkg) = key.split_once(r"\windowsapps\").and_then(|(_, p)| p.split('\\').next()) {
        let (name, hash) = (pkg.split('_').next()?, pkg.rsplit('_').next()?);
        return store_app(&format!("{name}_{hash}!"));
    }
    let file = key.rsplit('\\').next()?;
    if file == "explorer.exe" { return Some("File Explorer".into()) } // its shortcut names no exe
    // a shortcut with arguments may be one of many uses of a shared exe (cmd.exe), so only a sole one counts
    let same: Vec<&Link> = links.iter().filter(|l| l.exe.to_lowercase() == key).collect();
    if let Some(l) = same.iter().filter(|l| !l.args || same.len() == 1).min_by_key(|l| l.name.len()) { return Some(l.name.clone()) }
    // apps whose shortcut runs a launcher (Discord, Zalo): go by the name
    let plain = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let stem = plain(file.strip_suffix(".exe")?);
    links.iter().find(|l| !stem.is_empty() && plain(&l.name) == stem).map(|l| l.name.clone())
}

/// Write via a temp file and a rename, so the bar never reads half a file.
fn write_atomic(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, p)
}

// ---------------------------------------------------------------- pixels

/// Bring a 32-bit BGRA image to premultiplied alpha, the form it is cached in. GetImage should
/// already give that, but a straight-alpha image (a colour above its alpha) is multiplied here,
/// and one with no alpha at all (every pixel 0) is made opaque rather than invisible.
fn premultiply(px: &mut [u8]) {
    if px.chunks(4).all(|p| p[3] == 0) {
        if px.iter().any(|&b| b != 0) { px.chunks_mut(4).for_each(|p| p[3] = 255) }
        return;
    }
    if px.chunks(4).all(|p| p[..3].iter().all(|&c| c <= p[3])) { return }
    for p in px.chunks_mut(4) {
        let a = p[3] as u32;
        for c in &mut p[..3] { *c = ((*c as u32 * a + 127) / 255) as u8 }
    }
}

/// Premultiplied to straight alpha: icons (CreateIconIndirect, like .ico files) take straight.
fn unpremultiply(px: &[u8]) -> Vec<u8> {
    px.chunks(4).flat_map(|p| {
        let a = p[3] as u32;
        let f = |c: u8| (c as u32 * 255 + a / 2).checked_div(a).unwrap_or(0).min(255) as u8; // a == 0: 0
        [f(p[0]), f(p[1]), f(p[2]), p[3]]
    }).collect()
}

/// A 32-bit `n` x `n` bitmap.
fn header(n: i32) -> BITMAPINFO {
    // top-down (negative height), so rows come out in reading order whatever the source bitmap is
    BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: n, biHeight: -n, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() }
}

/// The side of a square 32-bit image `len` bytes long; None if it isn't one. The cache's files say
/// their size this way, so one written at another display scaling still loads (just less sharp).
fn side(len: usize) -> Option<i32> {
    let n = ((len / 4) as f64).sqrt().round() as i32;
    (n > 0 && n as usize * n as usize * 4 == len).then_some(n)
}

/// A square `n` px image scaled to `m` px, each new pixel the average of the area it covers.
fn resize(src: &[u8], n: i32, m: i32) -> Vec<u8> {
    if n == m { return src.to_vec() }
    let k = n as f32 / m as f32;
    // the source pixels under new pixel i, with how much of each
    let spans: Vec<Vec<(usize, f32)>> = (0..m).map(|i| {
        let (a, b) = (i as f32 * k, (i + 1) as f32 * k);
        (a as i32..(b.ceil() as i32).min(n)).map(|s| (s as usize, (b.min(s as f32 + 1.0) - a.max(s as f32)).max(0.0) / k)).collect()
    }).collect();
    let mut out = Vec::with_capacity((m * m * 4) as usize);
    for ys in &spans {
        for xs in &spans {
            let mut sum = [0f32; 4];
            for &(y, wy) in ys { for &(x, wx) in xs { for (c, s) in sum.iter_mut().enumerate() { *s += src[(y * n as usize + x) * 4 + c] as f32 * wx * wy } } }
            out.extend(sum.map(|s| (s + 0.5) as u8));
        }
    }
    out
}

/// The cached icon of an app (its AUMID or its shortcut's path) as px(size) square premultiplied pixels.
pub(crate) fn image(id: &str, size: i32) -> Option<Vec<u8>> {
    let src = std::fs::read(dir().join(icon_file(id))).ok()?;
    Some(resize(&src, side(src.len())?, px(size)))
}

/// The premultiplied BGRA pixels of an `n` x `n` bitmap, which is deleted.
unsafe fn bitmap_pixels(bmp: HBITMAP, n: i32) -> Option<Vec<u8>> {
    let mut bm = BITMAP::default();
    let got = GetObjectW(bmp.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut c_void));
    let mut px = vec![0u8; (n * n * 4) as usize];
    // ponytail: anything but exactly n x n is skipped (GetImage scales icons to the size asked for)
    let rows = if got != 0 && bm.bmWidth == n && bm.bmHeight.abs() == n {
        let mut bi = header(n);
        let dc = GetDC(None);
        let rows = GetDIBits(dc, bmp, 0, n as u32, Some(px.as_mut_ptr() as *mut c_void), &mut bi, DIB_RGB_COLORS);
        ReleaseDC(None, dc);
        rows
    } else { 0 };
    let _ = DeleteObject(bmp.into());
    (rows == n).then(|| { premultiply(&mut px); px })
}

/// An icon from cached premultiplied pixels (a square image).
unsafe fn make_icon(px: &[u8]) -> Option<HICON> {
    let n = side(px.len())?;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let color = CreateDIBSection(None, &header(n), DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    std::ptr::copy_nonoverlapping(unpremultiply(px).as_ptr(), bits as *mut u8, px.len());
    let zeros = vec![0u8; ((n + 15) / 16 * 2 * n) as usize]; // 1 bpp mask, WORD-aligned rows; alpha rules anyway
    let mask = CreateBitmap(n, n, 1, 1, Some(zeros.as_ptr() as *const c_void));
    let icon = CreateIconIndirect(&ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color });
    // the icon holds its own copies
    let _ = DeleteObject(color.into());
    let _ = DeleteObject(mask.into());
    icon.ok()
}

thread_local!(static ICONS: RefCell<HashMap<String, HICON>> = RefCell::new(HashMap::new()));

/// The cached icon of a packaged app at the taskbar's size, as an HICON owned here: one per AUMID for
/// the life of the bar. None while it isn't cached (asked again next time).
// ponytail: an app update that changes its icon shows the old one until rbar restarts.
pub(crate) fn icon(aumid: &str) -> Option<HICON> {
    let key = aumid.to_lowercase();
    if let Some(i) = ICONS.with(|m| m.try_borrow().ok().and_then(|m| m.get(&key).copied())) { return Some(i) }
    let icon = unsafe { make_icon(&image(aumid, 16)?)? };
    ICONS.with(|m| m.try_borrow_mut().ok().map(|mut m| m.insert(key, icon)));
    Some(icon)
}

// ---------------------------------------------------------------- the bar's side

static RUNNING: AtomicBool = AtomicBool::new(false);
static BAR: AtomicIsize = AtomicIsize::new(0);

/// Note the bar window (told with WM_APPS after each refresh) and refresh the cache.
pub(crate) fn start(bar: HWND) {
    BAR.store(bar.0 as isize, Relaxed);
    refresh(Duration::ZERO);
}

/// Rebuild the cache in a background `rbar --apps` unless it is younger than `max_age` or a
/// rebuild is already running. Never blocks: the bar hears WM_APPS when it is done.
pub(crate) fn refresh(max_age: Duration) {
    let age = index().metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_some_and(|a| a < max_age) || RUNNING.swap(true, Relaxed) { return }
    // ponytail: no timeout; a child that hangs stops further refreshes until rbar restarts
    std::thread::spawn(|| {
        if let Ok(exe) = std::env::current_exe() { let _ = Command::new(exe).arg("--apps").creation_flags(NO_WINDOW).status(); }
        RUNNING.store(false, Relaxed);
        let bar = BAR.load(Relaxed);
        if bar != 0 { unsafe { let _ = PostMessageW(Some(HWND(bar as *mut c_void)), WM_APPS, WPARAM(0), LPARAM(0)); } }
    });
}

/// The AppUserModelID a window declares (Store apps' ApplicationFrameWindow carries the hosted app's).
pub(crate) unsafe fn aumid_of(h: HWND) -> Option<String> {
    let store: IPropertyStore = SHGetPropertyStoreForWindow(h).ok()?;
    let mut v = store.GetValue(&PKEY_APP_ID).ok()?;
    let id = PropVariantToBSTR(&v).map(|b| b.to_string()).unwrap_or_default();
    let _ = PropVariantClear(&mut v);
    (!id.is_empty()).then_some(id)
}

// ---------------------------------------------------------------- `rbar --apps`

unsafe fn display(item: &IShellItem, kind: SIGDN) -> Option<String> {
    let p = item.GetDisplayName(kind).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const c_void));
    s.filter(|s| !s.is_empty())
}

/// Cache `item`'s icon under `file`; false if it has none.
unsafe fn cache_icon(item: &IShellItem, file: &str) -> bool {
    let (n, p) = (px(SIZE_PX), dir().join(file));
    let px = item.cast::<IShellItemImageFactory>().ok()
        .and_then(|f| f.GetImage(SIZE { cx: n, cy: n }, SIIGBF_ICONONLY).ok())
        .and_then(|b| bitmap_pixels(b, n));
    // most icons are unchanged since last time: leave those files alone
    px.is_some_and(|px| std::fs::read(&p).ok().as_deref() == Some(&px[..]) || write_atomic(&p, &px).is_ok())
}

/// The exe a shortcut runs, and whether it passes arguments.
unsafe fn resolve(lnk: &std::path::Path) -> Option<(String, bool)> {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    link.cast::<IPersistFile>().ok()?.Load(PCWSTR(wide(&lnk.to_string_lossy()).as_ptr()), STGM_READ).ok()?;
    let (mut exe, mut args) = ([0u16; 1024], [0u16; 1024]);
    link.GetPath(&mut exe, std::ptr::null_mut(), 0).ok()?;
    let _ = link.GetArguments(&mut args);
    let exe = String::from_utf16_lossy(&exe[..exe.iter().position(|&c| c == 0)?]);
    exe.to_lowercase().ends_with(".exe").then_some((exe, args[0] != 0))
}

/// Look up every Start Menu shortcut, caching the icons that are new or older than what they show.
unsafe fn cache_links() -> Vec<Link> {
    let time = |p: &std::path::Path| p.metadata().and_then(|m| m.modified()).ok();
    let full = (px(SIZE_PX) * px(SIZE_PX) * 4) as u64;
    search::scan().into_iter().map(|(name, path)| {
        let (exe, args) = resolve(&path).unwrap_or_default();
        let id = path.to_string_lossy().into_owned();
        let icon = dir().join(icon_file(&id));
        let fresh = icon.metadata().is_ok_and(|m| m.len() == full)
            && time(&icon) > time(&path) && time(&icon) > time(std::path::Path::new(&exe));
        if !fresh {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide(&id).as_ptr()), None) { cache_icon(&item, &icon_file(&id)); }
        }
        Link { name, path, exe, args }
    }).collect()
}

/// `rbar --apps`: list the packaged apps in shell:AppsFolder and the shortcuts, and rewrite the cache.
pub(crate) unsafe fn main() {
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let dir = dir();
    if std::fs::create_dir_all(&dir).is_err() { return }
    let Ok(folder) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None) else { return };
    let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None::<&IBindCtx>, &BHID_EnumItems) else { return };
    let (mut apps, mut seen) = (Vec::new(), HashSet::new());
    loop {
        let (mut one, mut n) = ([None], 0u32);
        // S_FALSE (also Ok) with nothing fetched is the end
        if items.Next(&mut one, Some(&mut n)).is_err() || n == 0 { break }
        let Some(item) = one[0].take() else { break };
        let (Some(name), Some(aumid)) = (display(&item, SIGDN_NORMALDISPLAY), display(&item, SIGDN_PARENTRELATIVEPARSING)) else { continue };
        if !is_aumid(&aumid) || !seen.insert(aumid.to_lowercase()) { continue }
        let file = icon_file(&aumid);
        let ok = cache_icon(&item, &file);
        apps.push(App { name, aumid, icon: if ok { file } else { String::new() } });
    }
    let links = cache_links();
    if write_atomic(&links_index(), serde_json::to_string(&links).unwrap_or_default().as_bytes()).is_err() { return }
    if write_atomic(&index(), to_json(&apps).as_bytes()).is_err() { return }
    // drop the icons of apps since uninstalled
    let mut keep: HashSet<String> = links.iter().map(|l| icon_file(&l.path.to_string_lossy())).collect();
    keep.extend(apps.into_iter().map(|a| a.icon));
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".bgra") && !keep.contains(&n) { let _ = std::fs::remove_file(e.path()); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aumids() {
        assert!(is_aumid("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        assert!(is_aumid("windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"));
        assert!(!is_aumid(r"{6D809377-6AF0-444B-8957-A3773F02200E}\Notepad++\notepad++.exe"));
        assert!(!is_aumid("Microsoft.Office.WINWORD.EXE.15")); // a desktop app's explicit AUMID
        assert!(!is_aumid(r"C:\odd!dir\app.exe"));
        assert!(!is_aumid("https://example.com/!x"));
        assert!(!is_aumid("!App"));
        assert!(!is_aumid("Pkg_hash!"));
    }

    #[test]
    fn icon_names_are_stable() {
        assert_eq!(icon_file(""), "cbf29ce484222325.bgra"); // FNV-1a 64 test vectors
        assert_eq!(icon_file("a"), "af63dc4c8601ec8c.bgra");
        assert_eq!(icon_file("A"), icon_file("a")); // case-insensitive, like the AUMIDs
        assert_ne!(icon_file("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"), icon_file("Microsoft.WindowsCamera_8wekyb3d8bbwe!App"));
    }

    #[test]
    fn index_round_trip() {
        let apps = vec![
            App { name: "Calculator".into(), aumid: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), icon: icon_file("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App") },
            App { name: "Café \"Ü\"".into(), aumid: "x_y!z".into(), icon: String::new() },
        ];
        assert_eq!(from_json(&to_json(&apps)), apps);
        assert_eq!(from_json("not json"), vec![]);
        assert_eq!(from_json("[{\"name\":\"a\"}]"), vec![]); // a missing field: no index rather than a wrong one
    }

    #[test]
    fn cached_icons_are_square() {
        assert_eq!([32 * 32 * 4, 40 * 40 * 4, 48 * 48 * 4, 56 * 56 * 4].map(side), [Some(32), Some(40), Some(48), Some(56)]);
        assert_eq!([0, 4 * 4 * 4 + 4, 32 * 32 * 4 - 1].map(side), [None, None, None]);
    }

    #[test]
    fn windows_find_their_app() {
        let link = |name: &str, exe: &str, args| Link { name: name.into(), path: PathBuf::new(), exe: exe.into(), args };
        let links = [
            link("Developer Prompt", r"C:\Windows\System32\cmd.exe", true),
            link("Command Prompt", r"C:\Windows\system32\cmd.exe", false),
            link("Visual Studio Code", r"C:\Code\Code.exe", false),
            link("Zalo", r"C:\Zalo\Zalo.exe", false),
            link("Discord", r"C:\Discord\Update.exe", true),
            link("A", r"C:\host.exe", true),
            link("B", r"C:\host.exe", true),
        ];
        let store = [App { name: "Claude".into(), aumid: "Claude_pzs8!Claude".into(), icon: String::new() }];
        let name = |key: &str| name_of(key, &links, &store);
        assert_eq!(name(r"c:\windows\system32\CMD.EXE").unwrap(), "Command Prompt");
        assert_eq!(name(r"C:\Code\Code.exe").unwrap(), "Visual Studio Code");
        assert_eq!(name(r"C:\Zalo\Zalo-26\Zalo.exe").unwrap(), "Zalo"); // versioned folder
        assert_eq!(name(r"C:\Discord\app-1.0\Discord.exe").unwrap(), "Discord");
        assert_eq!(name(r"C:\Program Files\WindowsApps\Claude_1.2.3.0_x64__pzs8\app\Claude.exe").unwrap(), "Claude");
        assert_eq!(name("app:Claude_pzs8!Claude").unwrap(), "Claude");
        assert_eq!(name(r"C:\Windows\explorer.exe").unwrap(), "File Explorer");
        assert_eq!(name(r"C:\host.exe"), None); // two uses of one exe: can't tell which
        assert_eq!(name("pid:12"), None);
    }

    #[test]
    fn resizing_averages() {
        let two = [[0u8; 4], [255; 4], [255; 4], [0; 4]].concat(); // 2 x 2 checkerboard
        assert_eq!(resize(&two, 2, 1), vec![128; 4]);
        assert_eq!(resize(&two, 2, 2), two);
        assert_eq!(resize(&[9u8; 40 * 40 * 4], 40, 24), vec![9; 24 * 24 * 4]); // flat stays flat
        assert_eq!(resize(&[255u8; 40 * 40 * 4], 40, 60), vec![255; 60 * 60 * 4]);
    }

    #[test]
    fn alpha() {
        let mut px = vec![200, 100, 50, 128, 0, 0, 0, 0]; // straight alpha: colours above alpha
        premultiply(&mut px);
        assert_eq!(px, vec![100, 50, 25, 128, 0, 0, 0, 0]);
        let before = px.clone();
        premultiply(&mut px); // already premultiplied: untouched
        assert_eq!(px, before);
        assert_eq!(unpremultiply(&px), vec![199, 100, 50, 128, 0, 0, 0, 0]);
        let mut opaque = vec![10, 20, 30, 0, 0, 0, 0, 0]; // no alpha channel at all
        premultiply(&mut opaque);
        assert_eq!(opaque, vec![10, 20, 30, 255, 0, 0, 0, 255]);
        let mut clear = vec![0; 8]; // fully transparent stays so
        premultiply(&mut clear);
        assert_eq!(clear, vec![0; 8]);
    }
}
