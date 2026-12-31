//! Control center: the panel under the "..." button, laid out like YASB's control_center widget
//! (system controls, quick actions, sliders, power). Pixel positions were measured from YASB.

use super::*;
use windows::Win32::System::{
    LibraryLoader::{GetProcAddress, LoadLibraryW},
    Shutdown::*,
};

const W: i32 = 360;
const HT: i32 = 532;
pub(crate) const BG: u32 = 0x080808;
pub(crate) const EDGE: u32 = 0x2b2b2b;
const BOX: u32 = 0x171717;
const BOX_EDGE: u32 = 0x222222;
const BOX_HOVER: u32 = 0x1d1d1d;
const ROUND: u32 = 0x1b1b1b;
const ROUND_HOVER: u32 = 0x383838;
const ON: u32 = 0x47aff5;
const ON_HOVER: u32 = 0x42a0df;
const LINE: u32 = 0x202020;
pub(crate) const DIM: u32 = 0x8b8b8b;
const SLIDE: u32 = 0xdb9ee5; // YASB's slider colour on this machine
const TRACK: u32 = 0x8f8f8f;
const KNOB: u32 = 0x404040;
const TRACK_X: (i32, i32) = (57, 273);
const WM_BRIGHTNESS: u32 = WM_APP + 3;
const WM_RADIOS: u32 = WM_APP + 10; // wparam: Wi-Fi on, lparam: Bluetooth on
const MEDIA_H: i32 = 61; // media row: 1 px divider, 12 px padding, 36 px thumbnail, 12 px padding
const MEDIA_BG: u32 = 0x060606; // YASB: black at 20% over the panel
const MEDIA_TIMER: usize = 7;

const QUICK: [(&str, char); 7] = [
    ("Do Not Disturb", '\u{F285}'),
    ("Mute", '\u{E74F}'),
    ("Mic Mute", '\u{F12E}'),
    ("Bluetooth", '\u{E702}'),
    ("Wi-Fi", '\u{E701}'),
    ("Dark Mode", '\u{E708}'),
    ("Sys Stats", '\u{E9D9}'),
];
const SLIDERS: [char; 3] = ['\u{E767}', '\u{E720}', '\u{E706}']; // volume, microphone, brightness
const MODES: [(u128, &str); 3] = [
    (0x961cc777_2547_4f9d_8174_7d86181b8a7a, "Best power efficiency"),
    (0, "Balanced"),
    (0xded574b5_45a0_4f42_8737_46345c09c238, "Best performance"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit { Profile, Settings, Power, Quick(usize), Slider(usize), Source(usize), Plan, Mode, Media(usize) }

struct Cc {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    hover: Option<Hit>,
    drag: Option<usize>,
    hits: Vec<(RECT, Hit)>,
    on: [bool; 7],
    level: [Option<f32>; 3],
    out: Option<IAudioEndpointVolume>,
    mic: Option<IAudioEndpointVolume>,
    plan: String,
    mode: Option<GUID>,
    media: Option<media::Now>, // None hides the media row, like YASB
}

thread_local!(static CC: RefCell<Option<Cc>> = const { RefCell::new(None) });
// set while click() holds the state outside CC (a menu is open): the panel exists, don't build another
thread_local!(static LENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

fn cc<T>(f: impl FnOnce(&mut Cc) -> T) -> Option<T> {
    CC.with(|c| c.try_borrow_mut().ok().and_then(|mut c| c.as_mut().map(f)))
}

// ---------------------------------------------------------------- system state

#[windows::core::interface("6BFF4732-81EC-4FFB-AE67-B6C1BC29631F")]
unsafe trait IQuietHoursSettings: IUnknown {
    fn get_profile(&self, profile: *mut PWSTR) -> HRESULT;
    fn put_profile(&self, profile: PCWSTR) -> HRESULT;
}
const QUIET_HOURS: GUID = GUID::from_u128(0xf53321fa_34f8_4b7f_b9a3_361877cb94cf);
const DND_OFF: &str = "Microsoft.QuietHoursProfile.Unrestricted";

/// Do Not Disturb, through the same undocumented shell interface YASB uses.
unsafe fn dnd() -> Option<bool> {
    let q: IQuietHoursSettings = CoCreateInstance(&QUIET_HOURS, None, CLSCTX_LOCAL_SERVER).ok()?;
    let mut p = PWSTR::null();
    q.get_profile(&mut p).ok().ok()?;
    let on = p.to_string().ok()? != DND_OFF;
    CoTaskMemFree(Some(p.0 as *const c_void));
    Some(on)
}

unsafe fn set_dnd(on: bool) {
    let Ok(q) = CoCreateInstance::<_, IQuietHoursSettings>(&QUIET_HOURS, None, CLSCTX_LOCAL_SERVER) else { return };
    let s = wide(if on { "Microsoft.QuietHoursProfile.PriorityOnly" } else { DND_OFF });
    let _ = q.put_profile(PCWSTR(s.as_ptr()));
}

const PERSONALIZE: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");

unsafe fn dark() -> bool {
    let (mut v, mut n) = (1u32, 4u32);
    let _ = RegGetValueW(HKEY_CURRENT_USER, PERSONALIZE, w!("AppsUseLightTheme"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut c_void), Some(&mut n));
    v == 0
}

unsafe fn set_dark(on: bool) {
    let v: u32 = if on { 0 } else { 1 };
    for name in [w!("AppsUseLightTheme"), w!("SystemUsesLightTheme")] {
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, PERSONALIZE, name, REG_DWORD.0, Some(&v as *const u32 as *const c_void), 4);
    }
    // tell open apps; on a thread because a slow app can hold this up
    std::thread::spawn(|| {
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(w!("ImmersiveColorSet").as_ptr() as isize), SMTO_ABORTIFHUNG, 200, None);
    });
}

/// Brightness of the built-in screen, read through WMI by PowerShell off the UI thread.
// ponytail: a PowerShell process per read/write instead of in-process WMI, which would keep
// several MB of WMI libraries loaded for good. Costs ~0.5 s per change.
fn read_brightness(win: HWND) {
    let win = win.0 as isize;
    std::thread::spawn(move || {
        let v = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "(Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightness -ErrorAction Stop | Select-Object -First 1).CurrentBrightness"])
            .creation_flags(NO_WINDOW)
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<usize>().ok());
        unsafe { let _ = PostMessageW(Some(HWND(win as *mut c_void)), WM_BRIGHTNESS, WPARAM(v.unwrap_or(usize::MAX)), LPARAM(0)); }
    });
}

fn set_brightness(pct: u32) {
    let cmd = format!("Get-CimInstance -Namespace root/WMI -ClassName WmiMonitorBrightnessMethods | Invoke-CimMethod -MethodName WmiSetBrightness -Arguments @{{Timeout=[uint32]0;Brightness=[byte]{pct}}}");
    let _ = Command::new("powershell.exe").args(["-NoProfile", "-Command", &cmd]).creation_flags(NO_WINDOW).spawn();
}

unsafe fn plan_name(g: &GUID) -> String {
    let mut buf = [0u16; 128];
    let mut n = (buf.len() * 2) as u32;
    let _ = PowerReadFriendlyName(None, Some(g), None, None, Some(buf.as_mut_ptr() as *mut u8), &mut n);
    String::from_utf16_lossy(&buf[..(n as usize / 2).min(buf.len())]).trim_end_matches('\0').to_string()
}

unsafe fn active_plan() -> Option<GUID> {
    let mut p: *mut GUID = std::ptr::null_mut();
    if PowerGetActiveScheme(None, &mut p).is_err() || p.is_null() { return None }
    let g = *p;
    let _ = LocalFree(Some(HLOCAL(p as *mut c_void)));
    Some(g)
}

unsafe fn plans() -> Vec<GUID> {
    let mut out = Vec::new();
    for i in 0.. {
        let mut g = GUID::zeroed();
        let mut n = size_of::<GUID>() as u32;
        if PowerEnumerate(None, None, None, ACCESS_SCHEME, i, Some(&mut g as *mut GUID as *mut u8), &mut n).is_err() { break }
        out.push(g);
    }
    out
}

/// Windows 11 power mode calls, looked up at run time since older builds lack them.
unsafe fn powrprof(name: PCSTR) -> Option<unsafe extern "system" fn(*mut GUID) -> u32> {
    let m = LoadLibraryW(w!("powrprof.dll")).ok()?;
    GetProcAddress(m, name).map(|f| std::mem::transmute(f))
}

/// The mode picked in Settings (for when plugged in), as YASB reads it. Not the "effective"
/// overlay, which Windows lowers to Best power efficiency while Energy Saver is on.
unsafe fn power_mode() -> Option<GUID> {
    let get = powrprof(s!("PowerGetUserConfiguredACPowerMode"))?;
    let mut g = GUID::zeroed();
    (get(&mut g) == 0).then_some(g)
}

unsafe fn set_power_mode(g: GUID) {
    for name in [s!("PowerSetUserConfiguredACPowerMode"), s!("PowerSetUserConfiguredDCPowerMode")] {
        if let Some(set) = powrprof(name) { let mut g = g; set(&mut g); }
    }
}

fn mode_name(g: &GUID) -> &'static str {
    MODES.iter().find(|m| m.0 == g.to_u128()).map_or("Custom", |m| m.1)
}

unsafe fn refresh(c: &mut Cc) {
    c.out = endpoint(eRender);
    c.mic = endpoint(eCapture);
    let mute = |v: &Option<IAudioEndpointVolume>| v.as_ref().and_then(|v| v.GetMute().ok()).is_some_and(|m| m.as_bool());
    let level = |v: &Option<IAudioEndpointVolume>| v.as_ref().and_then(|v| v.GetMasterVolumeLevelScalar().ok());
    // the radios answer later, with WM_RADIOS
    c.on = [dnd().unwrap_or(false), mute(&c.out), mute(&c.mic), c.on[3], c.on[4], dark(), cfg().has("stats")];
    c.level[0] = level(&c.out);
    c.level[1] = level(&c.mic);
    c.plan = active_plan().map_or("Unknown".into(), |g| plan_name(&g));
    c.mode = power_mode();
}

// ---------------------------------------------------------------- drawing

/// A horizontal slider like YASB's: grey track, coloured fill up to the knob, ringed knob.
pub(crate) unsafe fn slider(k: &mut Canvas, x0: i32, x1: i32, cy: i32, v: f32, hot: bool) {
    k.pill(x0, x1, cy - 2, cy + 2, 2.0, TRACK);
    let tx = x0 + (v.clamp(0.0, 1.0) * (x1 - x0) as f32).round() as i32;
    k.pill(x0, tx.max(x0 + 4), cy - 2, cy + 2, 2.0, SLIDE);
    k.pill(tx - 8, tx + 8, cy - 8, cy + 8, 8.0, if hot { 0x4a4a4a } else { KNOB });
    k.pill(tx - 4, tx + 4, cy - 4, cy + 4, 4.0, SLIDE);
}

fn slider_value(x: i32) -> f32 {
    ((x - TRACK_X.0) as f32 / (TRACK_X.1 - TRACK_X.0) as f32).clamp(0.0, 1.0)
}

unsafe fn paint(c: &mut Cc) {
    let ht = HT + if c.media.is_some() { MEDIA_H } else { 0 };
    let Some(mut k) = Canvas::new(px(W), px(ht)) else { return };
    let dc = k.dc;
    c.hits.clear();
    let hov = |h: Hit| c.hover == Some(h);
    let mut hits = Vec::new();
    let mut hit = |x0: i32, y0: i32, x1: i32, y1: i32, h: Hit| hits.push((RECT { left: x0, top: y0, right: x1, bottom: y1 }, h));
    k.boxed(0, W, 0, ht, 8.0, EDGE, BG);

    // system controls: profile, settings, power
    k.pill(16, 44, 13, 41, 14.0, 0xfafafa);
    label(dc, F_ICON, 30, 27, "\u{EA8C}", 0x8e8e8e, true);
    hit(16, 13, 44, 41, Hit::Profile);
    for (cx, glyph, h) in [(290, '\u{E713}', Hit::Settings), (328, '\u{E7E8}', Hit::Power)] {
        k.pill(cx - 16, cx + 16, 11, 43, 16.0, if hov(h) { ROUND_HOVER } else { ROUND });
        label(dc, F_ICON14, cx, 27, &glyph.to_string(), FG, true);
        hit(cx - 16, 11, cx + 16, 43, h);
    }

    // quick actions, three per row
    for (i, (name, glyph)) in QUICK.iter().enumerate() {
        let (x, y) = (16 + (i % 3) as i32 * 112, 60 + (i / 3) as i32 * 78);
        let (on, h) = (c.on[i], Hit::Quick(i));
        let fill = match (on, hov(h)) { (true, true) => ON_HOVER, (true, false) => ON, (false, true) => BOX_HOVER, _ => BOX };
        k.boxed(x, x + 104, y, y + 48, 6.0, if on { fill } else if hov(h) { 0x282828 } else { BOX_EDGE }, fill);
        label(dc, F_ICON, x + 52, y + 24, &glyph.to_string(), if on { 0 } else { FG }, true);
        label(dc, F_TEXT, x + 52, y + 63, name, FG, true);
        hit(x, y, x + 104, y + 48, h);
    }
    k.line(0, W, 310, LINE);

    // sliders
    for (i, glyph) in SLIDERS.iter().enumerate() {
        let (y0, cy) = (326 + i as i32 * 34, 343 + i as i32 * 34);
        label(dc, F_ICON, 18, cy, &glyph.to_string(), FG, false);
        match c.level[i] {
            Some(v) => {
                slider(&mut k, TRACK_X.0, TRACK_X.1, cy, v, c.drag == Some(i) || hov(Hit::Slider(i)));
                label(dc, F_TEXT, 286, cy, &format!("{:.0}%", v * 100.0), FG, false);
            }
            None => {
                k.pill(TRACK_X.0, TRACK_X.1, cy - 2, cy + 2, 2.0, TRACK);
                label(dc, F_TEXT, 286, cy, "-", DIM, false);
            }
        }
        if hov(Hit::Source(i)) { k.pill(316, 340, cy - 12, cy + 12, 6.0, 0x1f1f1f) }
        label(dc, F_SMALL, 328, cy, "\u{E972}", 0x999999, true);
        hit(TRACK_X.0 - 10, y0, TRACK_X.1 + 10, y0 + 34, Hit::Slider(i));
        hit(316, cy - 12, 340, cy + 12, Hit::Source(i));
    }
    k.line(0, W, 444, LINE);

    // power plan and power mode
    let mode = c.mode.map_or("Unavailable", |g| mode_name(&g));
    for (x0, title, value, h) in [(16, "Power Plan", c.plan.as_str(), Hit::Plan), (184, "Power Mode", mode, Hit::Mode)] {
        let (y0, enabled) = (461, h == Hit::Plan || c.mode.is_some());
        k.boxed(x0, x0 + 160, y0, y0 + 54, 6.0, BOX_EDGE, if hov(h) && enabled { BOX_HOVER } else { BOX });
        label(dc, F_TEXT11, x0 + 11, y0 + 17, title, DIM, false);
        label_fit(dc, F_TEXT13, x0 + 11, x0 + 130, y0 + 35, value, if enabled { FG } else { DIM }); // "..." before the arrow
        label(dc, F_ICON14, x0 + 142, y0 + 27, "\u{E76C}", DIM, true);
        if enabled { hit(x0, y0, x0 + 160, y0 + 54, h) }
    }

    // media: thumbnail, title over artist, previous / play-pause / next (YASB's media section)
    if let Some(m) = &c.media {
        k.line(0, W, HT, LINE);
        k.pill(1, W - 1, HT + 1, ht - 1, 7.0, MEDIA_BG);
        let (tx, ty, th) = (12, HT + 13, media::THUMB);
        match &m.thumb {
            // decoded at px(THUMB) square (media.rs); blended in physical pixels
            Some(t) if t.len() == (px(th) * px(th)) as usize => {
                let (tx, ty, th) = (px(tx), px(ty), px(th));
                let _ = GdiFlush();
                for y in 0..th {
                    for x in 0..th {
                        let a = rounded(x, y, 0, th, 0, th, 4.0 * scale());
                        let (s, p) = (t[(y * th + x) as usize], &mut k.px[((ty + y) * k.w + tx + x) as usize]);
                        let ch = |sh: u32| (((*p >> sh & 0xff) as f32 * (1.0 - a) + (s >> sh & 0xff) as f32 * a) as u32) << sh;
                        *p = ch(16) | ch(8) | ch(0);
                    }
                }
            }
            _ => {
                k.pill(tx, tx + th, ty, ty + th, 4.0, 0x1c1c1c);
                label(dc, F_ICON, tx + th / 2, ty + th / 2, "\u{E8D6}", DIM, true);
            }
        }
        label_fit(dc, F_TEXT13, 56, 236, ty + 10, &m.title, FG);
        label_fit(dc, F_TEXT, 56, 236, ty + 27, &m.artist, 0x848484);
        let play = if m.playing { '\u{E62E}' } else { '\u{F5B0}' };
        for (i, (x, glyph)) in [(244, '\u{E622}'), (280, play), (316, '\u{E623}')].into_iter().enumerate() {
            let (y0, h) = (ty + 2, Hit::Media(i));
            if m.can[i] && hov(h) { k.pill(x, x + 32, y0, y0 + 32, 6.0, 0x161616) }
            label(dc, F_ICON14, x + 16, y0 + 16, &glyph.to_string(), if m.can[i] { FG } else { DIM }, true);
            if m.can[i] { hit(x, y0, x + 32, y0 + 32, h) }
        }
    }

    c.hits = hits;
    k.clip_round(8.0);
    k.present(c.win, c.x, c.y);
}

// ---------------------------------------------------------------- input

/// Text from `x`, cut with "..." where it would pass `right` (logical pixels).
pub(crate) unsafe fn label_fit(dc: HDC, f: usize, x: i32, right: i32, cy: i32, s: &str, color: u32) {
    SelectObject(dc, font(f).into());
    SetTextColor(dc, cref(color));
    let rc = RECT { left: px(x), top: px(cy - 20), right: px(right), bottom: px(cy + 20) };
    draw_text(dc, s, rc, DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS);
}

unsafe fn hide(c: &Cc) { let _ = ShowWindow(c.win, SW_HIDE); }

unsafe fn set_level(c: &mut Cc, i: usize, x: i32) {
    let v = slider_value(x);
    c.level[i] = Some(v);
    let ep = if i == 0 { &c.out } else { &c.mic };
    if i < 2 { if let Some(ep) = ep { let _ = ep.SetMasterVolumeLevelScalar(v, std::ptr::null()); } }
}

unsafe fn click(c: &mut Cc, h: Hit) {
    match h {
        Hit::Profile => { hide(c); shell("ms-settings:yourinfo") }
        Hit::Settings => { hide(c); shell("ms-settings:") }
        Hit::Power => {
            let items = ["Lock", "Sleep", "Sign out", "Restart", "Shut down"].map(|s| (s.to_string(), false));
            let choice = pick(c.win, &items);
            hide(c);
            match choice {
                Some(0) => { let _ = LockWorkStation(); }
                Some(1) => { let _ = SetSuspendState(false, false, false); }
                Some(2) => { let _ = ExitWindowsEx(EWX_LOGOFF, SHTDN_REASON_FLAG_PLANNED); }
                Some(3) => { let _ = Command::new("shutdown.exe").args(["/r", "/t", "0"]).creation_flags(NO_WINDOW).spawn(); }
                Some(4) => { let _ = Command::new("shutdown.exe").args(["/s", "/t", "0"]).creation_flags(NO_WINDOW).spawn(); }
                _ => {}
            }
            return;
        }
        Hit::Quick(i) => {
            let on = !c.on[i];
            match i {
                0 => set_dnd(on),
                1 | 2 => {
                    let ep = if i == 1 { &c.out } else { &c.mic };
                    if let Some(ep) = ep { let _ = ep.SetMute(on, std::ptr::null()); }
                    if i == 1 { with(|st| { st.muted = on; super::paint(st) }); }
                }
                3 | 4 => { hide(c); radio::toggle(if i == 3 { radio::Page::Bluetooth } else { radio::Page::Wifi }, c.x + px(W), c.y, true); return }
                5 => set_dark(on),
                _ => set_stats(on),
            }
            c.on[i] = if i == 0 { dnd().unwrap_or(on) } else { on };
        }
        Hit::Source(i) => { hide(c); shell(if i == 2 { "ms-settings:display" } else { "ms-settings:sound" }); return }
        Hit::Plan => {
            let active = active_plan();
            let all = plans();
            let items: Vec<_> = all.iter().map(|g| (plan_name(g), Some(*g) == active)).collect();
            if let Some(i) = pick(c.win, &items) { let _ = PowerSetActiveScheme(None, Some(&all[i])); }
            refresh(c);
        }
        Hit::Mode => {
            let items: Vec<_> = MODES.iter().map(|m| (m.1.to_string(), c.mode.map(|g| g.to_u128()) == Some(m.0))).collect();
            if let Some(i) = pick(c.win, &items) { set_power_mode(GUID::from_u128(MODES[i].0)) }
            c.mode = power_mode();
        }
        Hit::Media(i) => {
            let cmd = [media::Cmd::Prev, media::Cmd::Toggle, media::Cmd::Next];
            if i == 1 { if let Some(m) = c.media.as_mut() { m.playing = !m.playing } } // show it now; the refresh confirms
            media::send(cmd.into_iter().nth(i).unwrap_or(media::Cmd::Refresh), c.win);
        }
        Hit::Slider(_) => {}
    }
    paint(c);
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (sx, sy) = ((lp.0 & 0xffff) as i16 as i32, (lp.0 >> 16 & 0xffff) as i16 as i32); // physical
    let (x, y) = (lg(sx), lg(sy)); // the mouse in the panel, logical
    let at = |c: &Cc| c.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h);
    match msg {
        WM_MOUSEMOVE => {
            cc(|c| {
                if let Some(i) = c.drag {
                    set_level(c, i, x);
                    paint(c);
                } else if at(c) != c.hover {
                    c.hover = at(c);
                    paint(c);
                }
            });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => { cc(|c| { if c.drag.is_none() { c.hover = None; paint(c) } }); }
        // capture taken away mid-drag (Win key, a popup): end the drag, or plain moves would keep setting levels
        WM_CAPTURECHANGED => { cc(|c| c.drag = None); }
        WM_LBUTTONDOWN => {
            cc(|c| {
                if let Some(Hit::Slider(i)) = at(c) {
                    if c.level[i].is_some() {
                        c.drag = Some(i);
                        SetCapture(h);
                        set_level(c, i, x);
                        paint(c);
                    }
                }
            });
        }
        WM_LBUTTONUP => {
            let dragged = cc(|c| c.drag.take()).flatten();
            match dragged {
                Some(i) => {
                    let _ = ReleaseCapture();
                    if i == 2 { if let Some(Some(v)) = cc(|c| c.level[2]) { set_brightness((v * 100.0).round() as u32) } }
                    cc(|c| paint(c));
                }
                // menus inside click() need the state unborrowed, so take it out first
                None => if let Some(Some(hit)) = cc(|c| at(c)) {
                    if let Some(mut c) = CC.with(|s| s.borrow_mut().take()) {
                        LENT.set(true);
                        click(&mut c, hit);
                        LENT.set(false);
                        CC.with(|s| *s.borrow_mut() = Some(c));
                    }
                },
            }
        }
        WM_TIMER if wp.0 == MEDIA_TIMER => {
            if IsWindowVisible(h).as_bool() { media::send(media::Cmd::Refresh, h) } else { let _ = KillTimer(Some(h), MEDIA_TIMER); }
        }
        media::WM_MEDIA => {
            cc(|c| {
                c.media = media::NOW.lock().ok().and_then(|n| n.clone());
                if IsWindowVisible(c.win).as_bool() { paint(c) }
            });
        }
        // wheel over the media row switches between apps that are playing, like YASB
        WM_MOUSEWHEEL => {
            cc(|c| {
                if c.media.is_some() && lg(sy - c.y) >= HT { // screen coords
                    media::send(media::Cmd::Switch(if (wp.0 >> 16) as i16 > 0 { -1 } else { 1 }), c.win);
                }
            });
        }
        WM_BRIGHTNESS => {
            cc(|c| {
                c.level[2] = (wp.0 <= 100).then(|| wp.0 as f32 / 100.0);
                if IsWindowVisible(c.win).as_bool() { paint(c) }
            });
        }
        WM_RADIOS => {
            cc(|c| {
                (c.on[3], c.on[4]) = (lp.0 != 0, wp.0 != 0);
                if IsWindowVisible(c.win).as_bool() { paint(c) }
            });
        }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { let _ = ShowWindow(h, SW_HIDE); }
        WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => { let _ = ShowWindow(h, SW_HIDE); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Open the panel with its top-right corner at screen (right, top), physical, or close it if it is open.
pub(crate) unsafe fn toggle(right: i32, top: i32) {
    if LENT.get() { return } // open, with a menu up
    if CC.with(|s| s.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-cc"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-cc"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
        CC.with(|s| *s.borrow_mut() = Some(Cc {
            win, x: 0, y: 0, hover: None, drag: None, hits: Vec::new(), on: [false; 7], level: [None; 3],
            out: None, mic: None, plan: String::new(), mode: None, media: None,
        }));
    }
    cc(|c| {
        if IsWindowVisible(c.win).as_bool() { return hide(c) }
        (c.x, c.y, c.hover, c.drag) = (right - px(W), top, None, None); // a drag cut short last time must not carry on
        refresh(c);
        paint(c);
        read_brightness(c.win);
        let win = c.win.0 as isize;
        radio::job(move || {
            let (wifi, bt) = radio::on();
            let _ = PostMessageW(Some(HWND(win as *mut c_void)), WM_RADIOS, WPARAM(wifi as usize), LPARAM(bt as isize));
        });
        media::send(media::Cmd::Refresh, c.win);
        SetTimer(Some(c.win), MEDIA_TIMER, 1000, None); // track and play state while open
        let _ = ShowWindow(c.win, SW_SHOW);
        let _ = SetForegroundWindow(c.win); // so clicking anywhere else closes it
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_maps_track_to_0_1() {
        assert_eq!(slider_value(TRACK_X.0), 0.0);
        assert_eq!(slider_value(TRACK_X.1), 1.0);
        assert_eq!(slider_value(0), 0.0);
        assert_eq!(slider_value(165), 0.5);
        assert_eq!(mode_name(&GUID::zeroed()), "Balanced");
        assert_eq!(mode_name(&GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238)), "Best performance");
    }
}
