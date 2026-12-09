//! Volume popup under the bar's volume icon, after YASB's audio menu: output devices (when
//! there are several; click to switch), the master volume slider, and an expander with a slider
//! per app (click an app's icon to mute it).

use super::cc::{slider, BG, EDGE};
use super::*;
use windows::Win32::{
    Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    System::Com::StructuredStorage::{PropVariantClear, PropVariantToBSTR},
};

const W: i32 = 300; // YASB .audio-menu min-width
const PAD: i32 = 10; // YASB menu margins
const DEV_H: i32 = 34; // device button: 30 tall + 2 margin above and below
const ROW_H: i32 = 32; // master slider row
const APP_H: i32 = 40; // app row: 40x40 icon box
const SLIDER_END: i32 = W - PAD - 24 - 12; // master slider stops before the 24 px expander button
const SELECTED: u32 = 0x393939; // white at 20% over the panel
const HOVER: u32 = 0x161616; // white at 6%
const APPS_BG: u32 = 0x161616; // white at 6%
const ICON_HOVER: u32 = 0x212121; // white at 10%
const WM_REFRESH: u32 = WM_APP + 5;

#[derive(Clone, Copy, PartialEq)]
enum Hit { Dev(usize), Master, Toggle, Icon(usize), App(usize) }

struct App { vols: Vec<ISimpleAudioVolume>, icon: HICON, level: f32, muted: bool }

struct Vol {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    devs: Vec<(String, String)>, // (id, name)
    current: String,
    master: Option<IAudioEndpointVolume>,
    level: f32,
    apps: Vec<App>,
    expanded: bool,
    hover: Option<Hit>,
    drag: Option<Hit>,
    hits: Vec<(RECT, Hit)>,
}

thread_local!(static VOL: RefCell<Option<Vol>> = const { RefCell::new(None) });

fn vol<T>(f: impl FnOnce(&mut Vol) -> T) -> Option<T> {
    VOL.with(|v| v.try_borrow_mut().ok().and_then(|mut v| v.as_mut().map(f)))
}

// ---------------------------------------------------------------- audio

/// Windows' undocumented "set default device" interface, which YASB (and the Sound settings
/// page) use. Only the slot we call matters; the ten before it are placeholders.
#[windows::core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn get_mix_format(&self) -> HRESULT;
    fn get_device_format(&self) -> HRESULT;
    fn reset_device_format(&self) -> HRESULT;
    fn set_device_format(&self) -> HRESULT;
    fn get_processing_period(&self) -> HRESULT;
    fn set_processing_period(&self) -> HRESULT;
    fn get_share_mode(&self) -> HRESULT;
    fn set_share_mode(&self) -> HRESULT;
    fn get_property_value(&self) -> HRESULT;
    fn set_property_value(&self) -> HRESULT;
    fn set_default_endpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
}
const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

unsafe fn set_default(id: &str) {
    let Ok(p) = CoCreateInstance::<_, IPolicyConfig>(&POLICY_CONFIG, None, CLSCTX_ALL) else { return };
    let w = wide(id);
    for role in [eConsole, eMultimedia, eCommunications] {
        let _ = p.set_default_endpoint(PCWSTR(w.as_ptr()), role);
    }
}

unsafe fn take_pwstr(p: PWSTR) -> String {
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const c_void));
    s
}

/// Active output devices as (id, friendly name), and the default one's id.
unsafe fn devices(e: &IMMDeviceEnumerator) -> (Vec<(String, String)>, String) {
    let mut out = Vec::new();
    if let Ok(col) = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
        for i in 0..col.GetCount().unwrap_or(0) {
            let Ok(d) = col.Item(i) else { continue };
            let Ok(id) = d.GetId() else { continue };
            let id = take_pwstr(id);
            let name = d.OpenPropertyStore(STGM_READ).and_then(|s| s.GetValue(&PKEY_Device_FriendlyName)).map(|mut v| {
                let n = PropVariantToBSTR(&v).map(|b| b.to_string()).unwrap_or_default();
                let _ = PropVariantClear(&mut v);
                n
            });
            out.push((id, name.unwrap_or_default()));
        }
    }
    let current = e.GetDefaultAudioEndpoint(eRender, eConsole).and_then(|d| d.GetId()).map(|p| take_pwstr(p)).unwrap_or_default();
    (out, current)
}

unsafe fn exe_icon(pid: u32) -> HICON {
    let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return HICON::default() };
    let mut buf = [0u16; 512];
    let mut n = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
    let _ = CloseHandle(p);
    if !ok { return HICON::default() }
    let mut fi = SHFILEINFOW::default();
    SHGetFileInfoW(PCWSTR(buf.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut fi), size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_SMALLICON);
    fi.hIcon
}

/// Apps with an audio session on the default output, one entry per process.
// ponytail: read when the popup opens; apps that start playing while it is open show next time.
unsafe fn apps(e: &IMMDeviceEnumerator) -> Vec<App> {
    let mut out: Vec<(u32, App)> = Vec::new();
    let Ok(dev) = e.GetDefaultAudioEndpoint(eRender, eConsole) else { return Vec::new() };
    let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { return Vec::new() };
    let Ok(list) = mgr.GetSessionEnumerator() else { return Vec::new() };
    for i in 0..list.GetCount().unwrap_or(0) {
        let Ok(s) = list.GetSession(i) else { continue };
        let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
        if s2.IsSystemSoundsSession() == S_OK || s.GetState().ok() == Some(AudioSessionStateExpired) { continue }
        let (Ok(pid), Ok(v)) = (s2.GetProcessId(), s.cast::<ISimpleAudioVolume>()) else { continue };
        match out.iter_mut().find(|(p, _)| *p == pid) {
            Some((_, a)) => a.vols.push(v),
            None => {
                let (level, muted) = (v.GetMasterVolume().unwrap_or(1.0), v.GetMute().map(|m| m.as_bool()).unwrap_or(false));
                out.push((pid, App { icon: exe_icon(pid), vols: vec![v], level, muted }));
            }
        }
    }
    out.into_iter().map(|(_, a)| a).collect()
}

unsafe fn refresh(v: &mut Vol) {
    for a in v.apps.drain(..) { let _ = DestroyIcon(a.icon); }
    let Ok(e) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return };
    (v.devs, v.current) = devices(&e);
    v.master = endpoint(eRender);
    v.level = v.master.as_ref().and_then(|m| m.GetMasterVolumeLevelScalar().ok()).unwrap_or(0.0);
    v.apps = apps(&e);
}

// ---------------------------------------------------------------- drawing

fn height(v: &Vol) -> i32 {
    let devs = if v.devs.len() > 1 { v.devs.len() as i32 * DEV_H } else { 0 };
    let apps = if v.expanded && !v.apps.is_empty() { 20 + 16 + v.apps.len() as i32 * APP_H } else { 0 };
    PAD + devs + ROW_H + apps + PAD
}

unsafe fn paint(v: &mut Vol) {
    let ht = height(v);
    let Some(mut k) = Canvas::new(px(W), px(ht)) else { return };
    let dc = k.dc;
    let hov = |h: Hit| v.hover == Some(h);
    let mut hits = Vec::new();
    let mut hit = |x0: i32, y0: i32, x1: i32, y1: i32, h: Hit| hits.push((RECT { left: x0, top: y0, right: x1, bottom: y1 }, h));
    k.boxed(0, W, 0, ht, 8.0, EDGE, BG);
    let mut y = PAD;

    // output devices, current one highlighted
    if v.devs.len() > 1 {
        for (i, (id, name)) in v.devs.iter().enumerate() {
            let (y0, h) = (y + 2, Hit::Dev(i));
            let fill = if *id == v.current { SELECTED } else if hov(h) { HOVER } else { BG };
            if fill != BG { k.pill(PAD, W - PAD, y0, y0 + 30, 4.0, fill) }
            cc::label_fit(dc, F_TEXT, PAD + 4, W - PAD - 8, y0 + 15, name, FG);
            hit(PAD, y0, W - PAD, y0 + 30, h);
            y += DEV_H;
        }
    }

    // master volume, and the button that shows the app list
    let cy = y + ROW_H / 2;
    slider(&mut k, PAD + 8, SLIDER_END, cy, v.level, v.drag == Some(Hit::Master) || hov(Hit::Master));
    hit(PAD, y, SLIDER_END + 8, y + ROW_H, Hit::Master);
    let bx = W - PAD - 24;
    if v.expanded || hov(Hit::Toggle) { k.pill(bx, bx + 24, cy - 12, cy + 12, 4.0, if hov(Hit::Toggle) { 0x262626 } else { 0x1f1f1f }) }
    label(dc, F_SMALL, bx + 12, cy, if v.expanded { "\u{E971}" } else { "\u{E972}" }, FG, true);
    hit(bx, cy - 12, bx + 24, cy + 12, Hit::Toggle);
    y += ROW_H;

    // per-app volume
    if v.expanded && !v.apps.is_empty() {
        let top = y + 20;
        k.pill(PAD, W - PAD, top, top + 16 + v.apps.len() as i32 * APP_H, 8.0, APPS_BG);
        for (i, a) in v.apps.iter().enumerate() {
            let (y0, ix) = (top + 8 + i as i32 * APP_H, PAD + 8);
            if hov(Hit::Icon(i)) { k.pill(ix, ix + 40, y0, y0 + 40, 6.0, ICON_HOVER) }
            k.draw_icon(ix + 12, y0 + 12, a.icon, 16); // the shell's small icon: already the scaled size
            if a.muted { grey(&mut k, ix + 12, y0 + 12, 16, APPS_BG) }
            hit(ix, y0, ix + 40, y0 + 40, Hit::Icon(i));
            let (sx0, sx1) = (ix + 40 + 8 + 8, W - PAD - 16);
            slider(&mut k, sx0, sx1, y0 + 20, a.level, v.drag == Some(Hit::App(i)) || hov(Hit::App(i)));
            hit(sx0 - 8, y0, sx1 + 8, y0 + 40, Hit::App(i));
        }
    }

    v.hits = hits;
    k.clip_round(8.0);
    k.present(v.win, v.x, v.y);
}

/// Muted apps: their icon turns grey and faint, like YASB's force_grayscale. `n` square at (x, y), logical.
unsafe fn grey(k: &mut Canvas, x: i32, y: i32, n: i32, bg: u32) {
    let (x, y, n) = (px(x), px(y), px(n)); // the square draw_icon covered
    let _ = GdiFlush();
    let ch = |p: u32, s: u32| (p >> s & 0xff) as f32;
    for yy in y..y + n {
        for xx in x..x + n {
            let p = &mut k.px[(yy * k.w + xx) as usize];
            let l = 0.3 * ch(*p, 16) + 0.59 * ch(*p, 8) + 0.11 * ch(*p, 0);
            let mix = |s: u32| ((l * 0.5 + ch(bg, s) * 0.5) as u32) << s;
            *p = mix(16) | mix(8) | mix(0);
        }
    }
}

// ---------------------------------------------------------------- input

fn level_at(x: i32, x0: i32, x1: i32) -> f32 { ((x - x0) as f32 / (x1 - x0) as f32).clamp(0.0, 1.0) }

unsafe fn set_level(v: &mut Vol, h: Hit, x: i32) {
    match h {
        Hit::Master => {
            v.level = level_at(x, PAD + 8, SLIDER_END);
            if let Some(m) = &v.master { let _ = m.SetMasterVolumeLevelScalar(v.level, std::ptr::null()); }
        }
        Hit::App(i) => {
            if let Some(a) = v.apps.get_mut(i) {
                a.level = level_at(x, PAD + 8 + 40 + 16, W - PAD - 16);
                for s in &a.vols { let _ = s.SetMasterVolume(a.level, std::ptr::null()); }
            }
        }
        _ => {}
    }
}

unsafe fn click(v: &mut Vol, h: Hit) {
    match h {
        Hit::Dev(i) => {
            if let Some((id, _)) = v.devs.get(i).cloned() {
                set_default(&id);
                refresh(v);
                with(|st| { st.vol = endpoint(eRender); super::paint(st) }); // the bar's icon follows the new device
            }
        }
        Hit::Toggle => v.expanded = !v.expanded,
        Hit::Icon(i) => {
            if let Some(a) = v.apps.get_mut(i) {
                a.muted = !a.muted;
                for s in &a.vols { let _ = s.SetMute(a.muted, std::ptr::null()); }
            }
        }
        _ => {}
    }
    paint(v);
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (sx, sy) = ((lp.0 & 0xffff) as i16 as i32, (lp.0 >> 16 & 0xffff) as i16 as i32); // physical
    let (x, y) = (lg(sx), lg(sy)); // the mouse in the popup, logical
    let at = |v: &Vol, x: i32, y: i32| v.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h);
    match msg {
        WM_MOUSEMOVE => {
            vol(|v| {
                if let Some(d) = v.drag {
                    set_level(v, d, x);
                    paint(v);
                } else if at(v, x, y) != v.hover {
                    v.hover = at(v, x, y);
                    paint(v);
                }
            });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => { vol(|v| if v.drag.is_none() { v.hover = None; paint(v) }); }
        // capture taken away mid-drag: end the drag, or plain moves would keep setting the volume
        WM_CAPTURECHANGED => { vol(|v| v.drag = None); }
        WM_LBUTTONDOWN => {
            vol(|v| {
                if let Some(d @ (Hit::Master | Hit::App(_))) = at(v, x, y) {
                    v.drag = Some(d);
                    SetCapture(h);
                    set_level(v, d, x);
                    paint(v);
                }
            });
        }
        WM_LBUTTONUP => {
            if vol(|v| v.drag.take()).flatten().is_some() {
                let _ = ReleaseCapture();
                vol(|v| paint(v));
            } else {
                vol(|v| if let Some(hit) = at(v, x, y) { click(v, hit) });
            }
        }
        // wheel: the slider under the mouse, else the master volume; 2% a step
        WM_MOUSEWHEEL => {
            vol(|v| {
                let (sx, sy) = (lg(sx - v.x), lg(sy - v.y)); // screen coords
                let step = if (wp.0 >> 16) as i16 > 0 { 0.02 } else { -0.02 };
                match at(v, sx, sy) {
                    Some(Hit::App(i)) => if let Some(a) = v.apps.get_mut(i) {
                        a.level = (a.level + step).clamp(0.0, 1.0);
                        for s in &a.vols { let _ = s.SetMasterVolume(a.level, std::ptr::null()); }
                    },
                    _ => {
                        v.level = (v.level + step).clamp(0.0, 1.0);
                        if let Some(m) = &v.master { let _ = m.SetMasterVolumeLevelScalar(v.level, std::ptr::null()); }
                    }
                }
                paint(v);
            });
        }
        WM_REFRESH => { vol(|v| { refresh(v); paint(v) }); }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { let _ = ShowWindow(h, SW_HIDE); }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => { let _ = ShowWindow(h, SW_HIDE); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Open the popup centred under screen x `cx` with its top at `top` (physical), or close it if it is open.
pub(crate) unsafe fn toggle(cx: i32, top: i32) {
    if VOL.with(|v| v.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-volume"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-volume"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
        VOL.with(|v| *v.borrow_mut() = Some(Vol {
            win, x: 0, y: 0, devs: Vec::new(), current: String::new(), master: None, level: 0.0,
            apps: Vec::new(), expanded: false, hover: None, drag: None, hits: Vec::new(),
        }));
    }
    vol(|v| {
        if IsWindowVisible(v.win).as_bool() { let _ = ShowWindow(v.win, SW_HIDE); return }
        refresh(v);
        (v.x, v.y, v.hover, v.drag) = ((cx - px(W) / 2).clamp(px(4), GetSystemMetrics(SM_CXSCREEN) - px(W) - px(4)), top, None, None);
        paint(v);
        let _ = ShowWindow(v.win, SW_SHOW);
        let _ = SetForegroundWindow(v.win); // so clicking anywhere else closes it
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_positions() {
        assert_eq!(level_at(PAD + 8, PAD + 8, SLIDER_END), 0.0);
        assert_eq!(level_at(SLIDER_END + 50, PAD + 8, SLIDER_END), 1.0);
        assert!((level_at((PAD + 8 + SLIDER_END) / 2, PAD + 8, SLIDER_END) - 0.5).abs() < 0.01);
    }
}
