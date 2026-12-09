//! What's playing, through Windows' media sessions (the same source as YASB's media section and
//! the Windows volume flyout). Runs on its own thread: WinRT calls block, and the panel must not.

use super::*;
use std::sync::{mpsc, Mutex};
use windows::{
    Media::Control::*,
    Storage::Streams::IRandomAccessStreamReference,
    Win32::{Graphics::Imaging::*, System::WinRT::CreateStreamOverRandomAccessStream},
};

pub(crate) const THUMB: i32 = 36; // YASB thumbnail_size, logical
pub(crate) const WM_MEDIA: u32 = WM_APP + 7; // posted to every window that asked, when NOW changes

#[derive(Clone)]
pub(crate) struct Now {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can: [bool; 3], // previous, play/pause, next
    pub thumb: Option<Vec<u32>>, // px(THUMB) square (physical pixels), premultiplied BGRA
}

pub(crate) enum Cmd { Refresh, Switch(i32), Prev, Toggle, Next }

static TX: Mutex<Option<mpsc::Sender<Cmd>>> = Mutex::new(None);
static WATCH: Mutex<Vec<isize>> = Mutex::new(Vec::new()); // the bar and the panel, once they've asked
pub(crate) static NOW: Mutex<Option<Now>> = Mutex::new(None);

/// Queue a command; the result arrives as WM_MEDIA on `notify` (and every window that asked
/// before). Starts the thread on first use.
pub(crate) fn send(cmd: Cmd, notify: HWND) {
    if let Ok(mut w) = WATCH.lock() {
        if !w.contains(&(notify.0 as isize)) { w.push(notify.0 as isize) }
    }
    let Ok(mut tx) = TX.lock() else { return };
    if tx.is_none() {
        let (t, r) = mpsc::channel();
        std::thread::spawn(move || worker(r));
        *tx = Some(t);
    }
    if let Some(t) = tx.as_ref() { let _ = t.send(cmd); }
}

fn worker(rx: mpsc::Receiver<Cmd>) {
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    let Ok(mgr) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|a| a.join()) else { return };
    let mut picked: Option<String> = None; // app the user scrolled to; None = Windows' choice
    let (mut art_key, mut art) = (String::new(), None);
    while let Ok(cmd) = rx.recv() {
        let sessions: Vec<_> = mgr.GetSessions().map(|v| (0..v.Size().unwrap_or(0)).filter_map(|i| v.GetAt(i).ok()).collect()).unwrap_or_default();
        let id = |s: &GlobalSystemMediaTransportControlsSession| s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
        let current = mgr.GetCurrentSession().ok().map(|s| id(&s));
        // the app scrolled to, or Windows' choice once that one has no session any more
        let find = |want: &String| sessions.iter().position(|s| &id(s) == want);
        let mut i = picked.as_ref().and_then(find).or_else(|| current.as_ref().and_then(find)).unwrap_or(0);
        if let Cmd::Switch(d) = cmd {
            if !sessions.is_empty() {
                i = (i as i32 + d).rem_euclid(sessions.len() as i32) as usize;
                picked = Some(id(&sessions[i]));
            }
        }
        let s = sessions.get(i);
        if let Some(s) = s {
            let acted = match cmd {
                Cmd::Prev => s.TrySkipPreviousAsync().and_then(|a| a.join()).is_ok(),
                Cmd::Toggle => s.TryTogglePlayPauseAsync().and_then(|a| a.join()).is_ok(),
                Cmd::Next => s.TrySkipNextAsync().and_then(|a| a.join()).is_ok(),
                _ => false,
            };
            if acted { std::thread::sleep(Duration::from_millis(300)) } // let the player update
        }
        let now = s.and_then(|s| read(s, &id(s), &mut art_key, &mut art));
        if let Ok(mut n) = NOW.lock() { *n = now; }
        let watch = WATCH.lock().map(|w| w.clone()).unwrap_or_default();
        for h in watch { unsafe { let _ = PostMessageW(Some(HWND(h as *mut c_void)), WM_MEDIA, WPARAM(0), LPARAM(0)); } }
    }
}

fn read(s: &GlobalSystemMediaTransportControlsSession, app: &str, art_key: &mut String, art: &mut Option<Vec<u32>>) -> Option<Now> {
    let props = s.TryGetMediaPropertiesAsync().ok()?.join().ok()?;
    let text = |r: windows::core::Result<HSTRING>, empty: &str| {
        let t = r.map(|h| h.to_string()).unwrap_or_default();
        if t.is_empty() { empty.to_string() } else { t }
    };
    let (title, artist) = (text(props.Title(), "Unknown Title"), text(props.Artist(), "Unknown Artist"));
    let info = s.GetPlaybackInfo().ok()?;
    let playing = info.PlaybackStatus().ok() == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
    let can = info.Controls().ok().map_or([true; 3], |c| {
        [c.IsPreviousEnabled().unwrap_or(true), c.IsPlayPauseToggleEnabled().unwrap_or(true), c.IsNextEnabled().unwrap_or(true)]
    });
    // album art only when the track changes
    let key = format!("{app}|{title}|{artist}");
    if key != *art_key {
        *art_key = key;
        *art = props.Thumbnail().ok().and_then(|t| unsafe { thumbnail(&t) });
    }
    Some(Now { title, artist, playing, can, thumb: art.clone() })
}

unsafe fn thumbnail(r: &IRandomAccessStreamReference) -> Option<Vec<u32>> {
    let stream = r.OpenReadAsync().ok()?.join().ok()?;
    let istream: IStream = CreateStreamOverRandomAccessStream(&stream).ok()?;
    let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let dec = f.CreateDecoderFromStream(&istream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    wall::cover(&f, &dec, px(THUMB), px(THUMB), 2)
}
