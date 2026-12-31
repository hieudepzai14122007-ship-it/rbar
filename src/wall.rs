//! Wallpaper gallery and transition, after YASB's wallpapers widget ("strip" gallery, "split"
//! engine animation). Strip: a full-width band of slanted cards across the middle of the screen;
//! wheel or arrow keys scroll, click centres a card, double-click or Enter applies it.
//! Live wallpapers (folders, see live.rs) come first in it.

use super::*;
use std::{path::PathBuf, sync::mpsc, time::Instant};
use windows::Win32::Graphics::Imaging::*;

// The strip is drawn pixel by pixel, so it works in physical pixels: these sizes go through px().
const PITCH: i32 = 240; // card spacing (YASB image_width)
const HB: i32 = 427; // band height: 240 wide at 16:9, portrait
const SLANT: f32 = 0.21; // card edges lean ~12 degrees
const GAP: f32 = 3.0; // see-through gap between cards
const TW: i32 = PITCH + 90; // thumbnail covers the slanted card's bounding box (SLANT * HB ~ 90)
const FADE_STEP: f32 = 0.11; // 15 ms ticks, ~150 ms fade like YASB
const SPLIT_MS: f32 = 1200.0; // YASB _ANIMATION_MS
const FADE_IN_MS: f32 = 50.0; // YASB fades the overlay in first
const TIMER: usize = 1;

struct Gal {
    win: HWND,
    x: i32,
    y: i32,
    w: i32,
    files: Vec<PathBuf>,
    thumbs: Vec<Option<Vec<u32>>>,
    rx: Option<mpsc::Receiver<(usize, Vec<u32>)>>,
    current: Option<usize>,
    offset: f32,
    target: f32,
    alpha: f32,
    closing: bool,
    apply: Option<PathBuf>,
}

thread_local!(static GAL: RefCell<Option<Gal>> = const { RefCell::new(None) });

fn gal<T>(f: impl FnOnce(&mut Gal) -> T) -> Option<T> {
    GAL.with(|g| g.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Images in the wallpaper folder, sorted by name like YASB's scanner.
pub(crate) fn files() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(cfg().plugins.wallpaper.dir.clone()).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| ["jpg", "jpeg", "png", "bmp", "webp"].contains(&e.to_ascii_lowercase().as_str())))
        .collect();
    v.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    v
}

unsafe fn current_wallpaper() -> Option<PathBuf> {
    let mut buf = [0u16; 520];
    SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).ok()?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

unsafe fn set_wallpaper(p: &std::path::Path) {
    let w = wide(&p.to_string_lossy());
    let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(w.as_ptr() as *mut c_void), SPIF_UPDATEINIFILE | SPIF_SENDCHANGE);
}

// ---------------------------------------------------------------- image loading

unsafe fn factory() -> Option<IWICImagingFactory> {
    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
}

/// Decode `path` scaled to cover tw x th and cropped: centred across, and down by `1/ydiv` of the
/// overflow (2 = centred; Windows' Fill mode uses 3). Pixels are premultiplied BGRA.
unsafe fn decode_cover(f: &IWICImagingFactory, path: &std::path::Path, tw: i32, th: i32, ydiv: i32) -> Option<Vec<u32>> {
    let p = wide(&path.to_string_lossy());
    let dec = f.CreateDecoderFromFilename(PCWSTR(p.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
    cover(f, &dec, tw, th, ydiv)
}

/// Same as decode_cover, for an image already opened (album art comes as a stream).
pub(crate) unsafe fn cover(f: &IWICImagingFactory, dec: &IWICBitmapDecoder, tw: i32, th: i32, ydiv: i32) -> Option<Vec<u32>> {
    let frame = dec.GetFrame(0).ok()?;
    let (mut w, mut h) = (0u32, 0u32);
    frame.GetSize(&mut w, &mut h).ok()?;
    let scale = (tw as f64 / w.max(1) as f64).max(th as f64 / h.max(1) as f64);
    let (sw, sh) = (((w as f64 * scale).ceil() as i32).max(tw), ((h as f64 * scale).ceil() as i32).max(th));
    let sc = f.CreateBitmapScaler().ok()?;
    sc.Initialize(&frame, sw as u32, sh as u32, WICBitmapInterpolationModeFant).ok()?;
    let cv = f.CreateFormatConverter().ok()?;
    cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
    let rect = WICRect { X: (sw - tw) / 2, Y: (sh - th) / ydiv, Width: tw, Height: th };
    let mut px = vec![0u32; (tw * th) as usize];
    cv.CopyPixels(&rect, (tw * 4) as u32, std::slice::from_raw_parts_mut(px.as_mut_ptr() as *mut u8, px.len() * 4)).ok()?;
    Some(px)
}

/// Decode thumbnails off the UI thread, nearest the current card first.
fn load_thumbs(files: Vec<PathBuf>, first: usize) -> mpsc::Receiver<(usize, Vec<u32>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Some(f) = factory() else { return };
        let n = files.len();
        let order = (0..n).map(|d| if d % 2 == 0 { (first + d / 2) % n } else { (first + n - d / 2 - 1) % n });
        for i in order {
            let Some(px) = decode_cover(&f, &live::picture(&files[i]), px(TW), px(HB), 2) else { continue };
            if tx.send((i, px)).is_err() { return } // gallery closed
        }
    });
    rx
}

// ---------------------------------------------------------------- strip geometry

/// The band's geometry in physical pixels, worked out once per frame: card_at runs for every pixel,
/// and px() there (an atomic load and a rounding each) tripled the cost of a frame.
#[derive(Clone, Copy)]
struct Strip { w: f32, mid: f32, pitch: f32 }

impl Strip {
    fn new(w: i32) -> Strip { Strip { w: w as f32, mid: px(HB) as f32 / 2.0, pitch: px(PITCH) as f32 } }
}

/// Which card (unwrapped index) covers band pixel (x, y), and the horizontal distance from that
/// card's centre line. Cards lean right: the top of each card sits further right than its bottom.
fn card_at(x: i32, y: i32, s: Strip, offset: f32) -> (i64, f32) {
    let xm = x as f32 + 0.5 + SLANT * (y as f32 + 0.5 - s.mid); // slide the pixel to mid-height
    let k = ((xm - s.w / 2.0) / s.pitch + offset).round();
    (k as i64, xm - centre(k as i64, s, offset))
}

/// Mid-height centre x of card k.
fn centre(k: i64, s: Strip, offset: f32) -> f32 {
    s.w / 2.0 + (k as f32 - offset) * s.pitch
}

unsafe fn render(g: &Gal) {
    let (hb, tw, e) = (px(HB), px(TW), px(2)); // band height, thumbnail width, the current card's frame
    let Some(c) = Canvas::new(g.w, hb) else { return };
    let n = g.files.len() as i64;
    let strip = Strip::new(g.w);
    let half = strip.pitch / 2.0 - GAP * scale() / 2.0;
    if n > 0 {
        for y in 0..hb {
            for x in 0..g.w {
                let (k, local) = card_at(x, y, strip, g.offset);
                let a = (half - local.abs() + 0.5).clamp(0.0, 1.0);
                if a <= 0.0 { continue }
                let i = k.rem_euclid(n) as usize;
                let edge = g.current == Some(i) && (y < e || y >= hb - e || local.abs() > half - e as f32);
                let p = if edge {
                    0xffff_ffff
                } else if let Some(t) = &g.thumbs[i] {
                    let tx = (x as f32 - centre(k, strip, g.offset) + tw as f32 / 2.0) as i32;
                    t[(y * tw + tx.clamp(0, tw - 1)) as usize]
                } else {
                    0xff20_2020 // still loading
                };
                let ch = |s: u32| (((p >> s & 0xff) as f32 * a) as u32) << s;
                c.px[(y * g.w + x) as usize] = ch(24) | ch(16) | ch(8) | ch(0);
            }
        }
    }
    c.present_alpha(g.win, g.x, g.y, (g.alpha * 255.0) as u8);
}

unsafe fn set_alpha(g: &Gal) {
    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: (g.alpha * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8, ..zeroed() };
    let _ = UpdateLayeredWindow(g.win, None, None, None, None, None, COLORREF(0), Some(&blend), ULW_ALPHA);
}

// ---------------------------------------------------------------- gallery window

unsafe fn close(g: &mut Gal, apply: Option<PathBuf>) {
    if g.closing { return } // already fading out: a click elsewhere mustn't cancel the picked wallpaper
    g.closing = true;
    g.apply = apply;
}

/// Animation tick: scroll easing, fade, newly decoded thumbnails.
unsafe fn tick(g: &mut Gal) -> Option<PathBuf> {
    let mut dirty = false;
    while let Some(Ok((i, px))) = g.rx.as_ref().map(|r| r.try_recv()) {
        g.thumbs[i] = Some(px);
        dirty = true;
    }
    if g.offset != g.target {
        g.offset += (g.target - g.offset) * 0.25;
        if (g.target - g.offset).abs() < 0.002 { g.offset = g.target }
        dirty = true;
    }
    let goal = if g.closing { 0.0 } else { 1.0 };
    let faded = g.alpha != goal;
    g.alpha = if g.alpha < goal { (g.alpha + FADE_STEP).min(goal) } else { (g.alpha - FADE_STEP).max(goal) };
    if g.closing && g.alpha == 0.0 {
        let _ = KillTimer(Some(g.win), TIMER);
        let _ = ShowWindow(g.win, SW_HIDE);
        g.rx = None; // stops the loader
        g.thumbs = Vec::new(); // ~7 MB at 100%, only needed while open
        return g.apply.take();
    }
    if dirty { render(g) } else if faded { set_alpha(g) }
    None
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp.0 & 0xffff) as i16 as i32, (lp.0 >> 16 & 0xffff) as i16 as i32); // physical, like the strip
    let scroll = |d: f32| { gal(|g| g.target = (g.target + d).round()); };
    match msg {
        WM_TIMER => {
            if let Some(Some(p)) = gal(|g| tick(g)) { apply(p) }
        }
        WM_MOUSEWHEEL => scroll(if (wp.0 >> 16) as i16 > 0 { -1.0 } else { 1.0 }),
        WM_KEYDOWN => match VIRTUAL_KEY(wp.0 as u16) {
            VK_LEFT => scroll(-1.0),
            VK_RIGHT => scroll(1.0),
            VK_ESCAPE => { gal(|g| close(g, None)); }
            VK_RETURN => {
                gal(|g| {
                    let n = g.files.len() as i64;
                    if n > 0 { let p = g.files[(g.target as i64).rem_euclid(n) as usize].clone(); close(g, Some(p)) }
                });
            }
            _ => {}
        },
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
            gal(|g| {
                let n = g.files.len() as i64;
                if n == 0 { return }
                let (k, _) = card_at(x, y, Strip::new(g.w), g.offset);
                if msg == WM_LBUTTONDBLCLK {
                    let p = g.files[k.rem_euclid(n) as usize].clone();
                    close(g, Some(p));
                } else {
                    g.target = k as f32; // centre it
                }
            });
        }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { gal(|g| close(g, None)); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Open the gallery on the monitor under the cursor, or close it if open.
pub(crate) unsafe fn toggle() {
    if GAL.with(|g| g.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-gallery"), hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-gallery"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
        GAL.with(|g| *g.borrow_mut() = Some(Gal {
            win, x: 0, y: 0, w: 0, files: Vec::new(), thumbs: Vec::new(), rx: None, current: None,
            offset: 0.0, target: 0.0, alpha: 0.0, closing: false, apply: None,
        }));
    }
    gal(|g| {
        if IsWindowVisible(g.win).as_bool() { return close(g, None) }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..zeroed() };
        let _ = GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTOPRIMARY), &mut mi);
        let m = mi.rcMonitor;
        g.files = live::list();
        g.files.extend(files());
        let cur = live::current().or_else(|| current_wallpaper()).map(|c| c.to_string_lossy().to_lowercase());
        g.current = g.files.iter().position(|f| Some(f.to_string_lossy().to_lowercase()) == cur);
        let start = g.current.unwrap_or(0);
        (g.x, g.y, g.w) = (m.left, m.top + (m.bottom - m.top - px(HB)) / 2, m.right - m.left);
        (g.offset, g.target, g.alpha, g.closing, g.apply) = (start as f32, start as f32, 0.0, false, None);
        g.thumbs = vec![None; g.files.len()];
        g.rx = (!g.files.is_empty()).then(|| load_thumbs(g.files.clone(), start));
        render(g);
        let _ = ShowWindow(g.win, SW_SHOW);
        let _ = SetForegroundWindow(g.win); // keys, wheel, and closing when clicking elsewhere
        SetTimer(Some(g.win), TIMER, 15, None);
    });
}

// ---------------------------------------------------------------- split transition

static BUSY: AtomicBool = AtomicBool::new(false);

/// The window that draws the wallpaper, found the way YASB does it: ask Progman to spawn
/// WorkerW, use the WorkerW inside Progman (Windows 11 24H2+), else the top-level one that
/// follows the icon layer (older builds).
unsafe fn workerw() -> Option<HWND> {
    let progman = FindWindowW(w!("Progman"), None).ok()?;
    let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0), LPARAM(0), SMTO_NORMAL, 1000, None);
    let mut worker = FindWindowExW(Some(progman), None, w!("WorkerW"), None).ok().filter(|w| !w.is_invalid());
    if worker.is_none() {
        unsafe extern "system" fn find(h: HWND, lp: LPARAM) -> BOOL {
            if FindWindowExW(Some(h), None, w!("SHELLDLL_DefView"), None).is_ok_and(|d| !d.is_invalid()) {
                if let Ok(w) = FindWindowExW(None, Some(h), w!("WorkerW"), None) { *(lp.0 as *mut HWND) = w }
            }
            true.into()
        }
        let mut w = HWND::default();
        let _ = EnumWindows(Some(find), LPARAM(&mut w as *mut HWND as isize));
        worker = (!w.is_invalid()).then_some(w);
    }
    let worker = worker?;
    let _ = ShowWindow(worker, SW_SHOW);
    Some(worker)
}

// The frame the overlay shows; it paints from here on WM_PAINT (owned by the transition thread).
thread_local!(static FRAME: RefCell<Option<Canvas>> = const { RefCell::new(None) });

unsafe extern "system" fn fx_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1), // every pixel is painted
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(h, &mut ps);
            FRAME.with(|f| {
                if let Some(c) = f.borrow().as_ref() {
                    let _ = GdiFlush();
                    let _ = BitBlt(dc, 0, 0, c.w, c.h, Some(c.dc), 0, 0, SRCCOPY);
                }
            });
            let _ = EndPaint(h, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

/// YASB's "split": the new image is revealed in a band growing down from the top edge and one
/// growing up from the bottom edge, meeting in the middle when `t` reaches 1.
fn split_frame(out: &mut [u32], old: &[u32], new: &[u32], w: usize, h: usize, t: f32) {
    let half = ((h as f32 / 2.0 * t) as usize).max(1);
    for (y, (row, (o, n))) in out.chunks_exact_mut(w).zip(old.chunks_exact(w).zip(new.chunks_exact(w))).enumerate() {
        row.copy_from_slice(if y < half || y >= h.saturating_sub(half) { n } else { o });
    }
}

/// Play the split over the primary screen, then hand the image to Windows. Same steps as YASB's
/// WallpaperEngine: a layered window faded in from transparent, re-parented into WorkerW, painted
/// normally; 1.2 s with an ease-out curve; the wallpaper is set once the animation has finished.
// ponytail: animates the primary monitor only and assumes Fill fit (yours); other monitors just
// switch. YASB also handles span/tile/fit and every monitor.
unsafe fn transition(new: PathBuf) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let f = factory();
    let decode = |p: &std::path::Path| f.as_ref().and_then(|f| decode_cover(f, p, w, h, 3));
    // the old frame comes from Windows' own copy of what it is showing, like YASB
    let shown = PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Themes\TranscodedWallpaper");
    let old = decode(&shown).or_else(|| current_wallpaper().and_then(|p| decode(&p)));
    let (Some(old), Some(newpx), Some(worker)) = (old, decode(&new), workerw()) else { return set_wallpaper(&new) };

    let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
    let class = WNDCLASSW { lpfnWndProc: Some(fx_proc), hInstance: inst, lpszClassName: w!("rbar-wallfx"), ..zeroed() };
    RegisterClassW(&class);
    let ex = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
    let Ok(fx) = CreateWindowExW(ex, w!("rbar-wallfx"), w!(""), WS_POPUP, 0, 0, w, h, None, None, Some(inst), None) else {
        return set_wallpaper(&new);
    };
    let Some(c) = Canvas::new(w, h) else { let _ = DestroyWindow(fx); return set_wallpaper(&new) };
    split_frame(c.px, &old, &newpx, w as usize, h as usize, 0.0);
    FRAME.with(|fr| *fr.borrow_mut() = Some(c));
    let _ = SetLayeredWindowAttributes(fx, COLORREF(0), 0, LWA_ALPHA); // starts transparent

    // YASB's _attach_to_workerw: drop the layered bit while re-parenting, put it back, make it a
    // child, then cover the primary monitor (WorkerW spans every monitor).
    let exs = GetWindowLongPtrW(fx, GWL_EXSTYLE);
    SetWindowLongPtrW(fx, GWL_EXSTYLE, exs & !(WS_EX_LAYERED.0 as isize));
    let _ = SetParent(fx, Some(worker));
    SetWindowLongPtrW(fx, GWL_EXSTYLE, exs);
    let style = GetWindowLongPtrW(fx, GWL_STYLE);
    SetWindowLongPtrW(fx, GWL_STYLE, (style | WS_CHILD.0 as isize) & !(WS_POPUP.0 as isize));
    let mut r = RECT::default();
    let _ = GetWindowRect(worker, &mut r);
    let _ = SetWindowPos(fx, Some(HWND_TOP), -r.left, -r.top, w, h, SWP_NOACTIVATE | SWP_FRAMECHANGED);
    let _ = SetLayeredWindowAttributes(fx, COLORREF(0), 0, LWA_ALPHA);
    let _ = ShowWindow(fx, SW_SHOWNA);

    let pump = || {
        let mut m = MSG::default();
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() { DispatchMessageW(&m); }
    };
    let run = |ms: f32, frame: &mut dyn FnMut(f32)| {
        let start = Instant::now();
        loop {
            pump();
            let t = (start.elapsed().as_secs_f32() * 1000.0 / ms).min(1.0);
            frame(t);
            if t >= 1.0 { break }
            std::thread::sleep(Duration::from_millis(16));
        }
    };
    // 50 ms fade in of the old frame, then the 1.2 s split (OutQuad)
    run(FADE_IN_MS, &mut |t| { let _ = SetLayeredWindowAttributes(fx, COLORREF(0), (t * 255.0) as u8, LWA_ALPHA); });
    run(SPLIT_MS, &mut |t| {
        let e = 1.0 - (1.0 - t) * (1.0 - t);
        FRAME.with(|fr| if let Some(c) = fr.borrow_mut().as_mut() { split_frame(c.px, &old, &newpx, w as usize, h as usize, e) });
        let _ = InvalidateRect(Some(fx), None, false);
        let _ = UpdateWindow(fx);
    });
    set_wallpaper(&new); // the overlay already shows the new image, so the switch underneath is hidden
    let settle = Instant::now();
    while settle.elapsed() < Duration::from_millis(300) { pump(); std::thread::sleep(Duration::from_millis(16)); }
    let _ = DestroyWindow(fx); // may already be gone if Explorer rebuilt WorkerW
    FRAME.with(|fr| *fr.borrow_mut() = None);
}

/// Change the wallpaper: a picture with the split animation, a folder as a live wallpaper
/// (ignored while the last change is still going).
pub(crate) fn apply(path: PathBuf) {
    if BUSY.swap(true, Relaxed) { return }
    std::thread::spawn(move || {
        if path.is_dir() { live::play(&path) } else {
            live::stop();
            unsafe { transition(path) }
        }
        BUSY.store(false, Relaxed);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_geometry() {
        let w = Strip::new(1920);
        let mid = HB / 2;
        assert_eq!(card_at(960, mid, w, 0.0).0, 0); // centre card
        assert_eq!(card_at(960 + PITCH, mid, w, 0.0).0, 1);
        assert_eq!(card_at(960, mid, w, 3.0).0, 3); // scrolled
        // the lean: just right of the centre card's bottom edge is still card 0 at the top
        assert_eq!(card_at(960 + PITCH / 2 + 10, HB - 1, w, 0.0).0, 1);
        assert_eq!(card_at(960 + PITCH / 2 + 10, 0, w, 0.0).0, 0);
    }

    #[test]
    fn split_closes_from_top_and_bottom() {
        // a 1-pixel-wide, 8-row image: new rows come in from both edges, like YASB's _clip_split
        let (old, new) = ([1, 2, 3, 4, 5, 6, 7, 8], [9; 8]);
        let mut out = [0; 8];
        split_frame(&mut out, &old, &new, 1, 8, 0.0);
        assert_eq!(out, [9, 2, 3, 4, 5, 6, 7, 9]); // YASB keeps at least one row
        split_frame(&mut out, &old, &new, 1, 8, 0.5);
        assert_eq!(out, [9, 9, 3, 4, 5, 6, 9, 9]);
        split_frame(&mut out, &old, &new, 1, 8, 1.0);
        assert_eq!(out, [9; 8]);
    }
}
