//! Store (packaged) apps, which have no Start Menu shortcut: a short-lived `rbar --apps` lists
//! shell:AppsFolder and caches names and 32 px icons (scaled with the display) in
//! %LOCALAPPDATA%\rbar\apps\, so the shell's folder and imaging machinery never loads into the
//! bar. The bar only reads that cache.

use super::*;
use serde::Serialize;
use std::{collections::{HashMap, HashSet}, path::PathBuf};
use windows::Win32::{Foundation::PROPERTYKEY, System::Com::StructuredStorage::{PropVariantClear, PropVariantToBSTR}, UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow}};

pub(crate) const WM_APPS: u32 = WM_APP + 8; // posted to the bar when `rbar --apps` has rewritten the cache
const SIZE_PX: i32 = 32; // logical: the cache holds px(SIZE_PX) square icons, sharp in the search at any scale
// System.AppUserModel.ID (propkey.h), here rather than pulling in the EnhancedStorage bindings for one key
const PKEY_APP_ID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3), pid: 5 };

/// One packaged app in the index. `icon` is its icon's file name in the cache folder, empty if none.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub(crate) struct App { pub name: String, pub aumid: String, pub icon: String }

fn dir() -> PathBuf { PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join(r"rbar\apps") }
fn index() -> PathBuf { dir().join("apps.json") }

/// An item's parsing name inside shell:AppsFolder is a packaged app's AppUserModelID ("Family_hash!App");
/// desktop apps there are paths (found through their .lnk anyway) or AUMIDs without the '!'.
fn is_aumid(s: &str) -> bool {
    s.split_once('!').is_some_and(|(pkg, app)| !pkg.is_empty() && !app.is_empty()) && !s.contains(['\\', '/'])
}

/// Icon file name for an AUMID: FNV-1a of it lowercased, stable across runs and Rust versions.
fn icon_file(aumid: &str) -> String {
    let h = aumid.to_lowercase().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
    format!("{h:016x}.bgra")
}

fn to_json(apps: &[App]) -> String { serde_json::to_string(apps).unwrap_or_default() }
fn from_json(s: &str) -> Vec<App> { serde_json::from_str(s).unwrap_or_default() }

/// The cached index; empty until the first `rbar --apps` has finished.
pub(crate) fn load() -> Vec<App> { std::fs::read_to_string(index()).map(|s| from_json(&s)).unwrap_or_default() }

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

/// The cached icon of a packaged app, as an HICON owned here: one per AUMID for the life of the bar,
/// shared by the search and the taskbar. None while it isn't cached (asked again next time).
// ponytail: an app update that changes its icon shows the old one until rbar restarts.
pub(crate) fn icon(aumid: &str) -> Option<HICON> {
    let key = aumid.to_lowercase();
    if let Some(i) = ICONS.with(|m| m.try_borrow().ok().and_then(|m| m.get(&key).copied())) { return Some(i) }
    let px = std::fs::read(dir().join(icon_file(aumid))).ok()?;
    let icon = unsafe { make_icon(&px)? };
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

/// `rbar --apps`: list the packaged apps in shell:AppsFolder and rewrite the cache.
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
        let n = px(SIZE_PX);
        let px = item.cast::<IShellItemImageFactory>().ok()
            .and_then(|f| f.GetImage(SIZE { cx: n, cy: n }, SIIGBF_ICONONLY).ok())
            .and_then(|b| bitmap_pixels(b, n));
        let p = dir.join(&file);
        // most icons are unchanged since last time: leave those files alone
        let ok = px.is_some_and(|px| std::fs::read(&p).ok().as_deref() == Some(&px[..]) || write_atomic(&p, &px).is_ok());
        apps.push(App { name, aumid, icon: if ok { file } else { String::new() } });
    }
    if write_atomic(&index(), to_json(&apps).as_bytes()).is_err() { return }
    // drop the icons of apps since uninstalled
    let keep: HashSet<&str> = apps.iter().map(|a| a.icon.as_str()).collect();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".bgra") && !keep.contains(n.as_str()) { let _ = std::fs::remove_file(e.path()); }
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
