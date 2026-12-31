//! Wi-Fi and Bluetooth panels, under the network icon and the control center's tiles, in place of
//! Windows' own flyouts. Everything that talks to a radio blocks, so it runs on short-lived threads
//! that write STATE and post WM_RADIO; the panel only draws STATE. Nothing runs while it is closed.

use super::cc::{label_fit, BG, DIM, EDGE};
use super::*;
use windows::{
    Devices::{Enumeration::*, Radios::*},
    Foundation::{IReference, TypedEventHandler},
    Win32::NetworkManagement::WiFi::*,
};

const W: i32 = 360; // the control center's width: its tiles swap one for the other in place
const HEAD: i32 = 56;
const ROW: i32 = 48;
const FIELD: i32 = 40; // the password box an opened row grows
const ACT: i32 = 42; // its button
const LIST: i32 = 408; // tallest the list gets before it scrolls
const FOOT: i32 = 42;
const WM_RADIO: u32 = WM_APP + 9; // STATE changed; wparam 1: something was connected or switched
const BAD: u32 = 0xff8a80;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Page { Wifi, Bluetooth }

/// What a row stands for: a network by its SSID, a device by its Windows id.
#[derive(Clone, PartialEq, Debug)]
enum Id { Net(Vec<u8>), Dev(String), Wired, Location, Add }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Lock {
    Open,
    /// Joined with a password: the profile's <authentication> and <encryption>.
    Key(&'static str, &'static str),
    /// No password but encrypted (Enhanced Open).
    Owe,
    /// Company sign-in, WEP: left to Windows' settings.
    Other,
}

#[derive(Clone, PartialEq, Debug)]
struct Net { ssid: Vec<u8>, name: String, signal: Option<u32>, lock: Lock, on: bool, saved: Option<String> } // saved: its profile's name

#[derive(Clone, PartialEq, Debug)]
struct Dev { id: String, name: String, on: bool, audio: bool, container: u128, major: u16 }

/// A pairing code to show; `ask` when the user has to say it matches.
#[derive(Clone, PartialEq, Debug)]
struct Pin { code: String, ask: bool }

struct State {
    wifi: Option<bool>, // on, or None without an adapter
    bt: Option<bool>,
    ready: bool, // read at least once since the panel opened
    wired: bool,
    nets: Vec<Net>,
    denied: bool, // Windows won't list networks: `nets` are the saved ones
    devs: Vec<Dev>,
    found: Vec<Dev>, // not paired yet
    looking: bool,
    busy: Option<(Id, &'static str)>,
    note: Option<(Id, &'static str)>, // what went wrong
    done: Option<Id>, // the row whose button just did its job
    pin: Option<Pin>,
}
static STATE: Mutex<State> = Mutex::new(State {
    wifi: None, bt: None, ready: false, wired: false, nets: Vec::new(), denied: false, devs: Vec::new(), found: Vec::new(),
    looking: false, busy: None, note: None, done: None, pin: None,
});
fn state() -> std::sync::MutexGuard<'static, State> { STATE.lock().unwrap_or_else(|e| e.into_inner()) }

static WIN: AtomicIsize = AtomicIsize::new(0);
static SESSION: AtomicU32 = AtomicU32::new(0); // moves on when the panel opens or closes: threads of the last one stop
static MATCHES: AtomicBool = AtomicBool::new(false); // the user said the pairing codes match

fn notify(changed: bool) {
    unsafe { let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_RADIO, WPARAM(changed as usize), LPARAM(0)); }
}

/// Run `f` off the UI thread, ready for COM and WinRT.
pub(crate) fn job(f: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        f();
        CoUninitialize();
    });
}

/// Run `f` as what the panel is busy with; the error it returns shows under row `id`.
fn work(id: Id, doing: &'static str, f: impl FnOnce() -> std::result::Result<(), &'static str> + Send + 'static) {
    let mut s = state();
    if s.busy.is_some() { return }
    (s.busy, s.note) = (Some((id.clone(), doing)), None);
    drop(s);
    job(move || {
        let r = f();
        for p in [Page::Wifi, Page::Bluetooth] { if matches!(id, Id::Net(_)) == (p == Page::Wifi) { read(p, false) } }
        let mut s = state();
        (s.busy, s.pin) = (None, None);
        match r { Ok(()) => s.done = Some(id), Err(e) => s.note = Some((id, e)) }
        drop(s);
        notify(true);
    });
}

// ---------------------------------------------------------------- radios

fn radio(kind: RadioKind) -> Option<Radio> {
    Radio::GetRadiosAsync().ok()?.join().ok()?.into_iter().find(|r| r.Kind() == Ok(kind))
}
fn is_on(kind: RadioKind) -> Option<bool> { radio(kind).map(|r| r.State() == Ok(RadioState::On)) }

/// Whether Wi-Fi and Bluetooth are on. Blocks.
pub(crate) fn on() -> (bool, bool) { (is_on(RadioKind::WiFi) == Some(true), is_on(RadioKind::Bluetooth) == Some(true)) }

fn switch(page: Page, on: bool) {
    let kind = if page == Page::Wifi { RadioKind::WiFi } else { RadioKind::Bluetooth };
    job(move || {
        if let Some(op) = radio(kind).and_then(|r| r.SetStateAsync(if on { RadioState::On } else { RadioState::Off }).ok()) { let _ = op.join(); }
        read(page, false);
        notify(true);
    });
}

/// Read everything `page` shows into STATE. `first`: sort afresh instead of keeping rows where they are.
fn read(page: Page, first: bool) {
    if page == Page::Wifi {
        let on = is_on(RadioKind::WiFi);
        let (wired, list) = unsafe { (net::wired(), if on == Some(true) { wlan(|h, g| networks(h, g)) } else { None }) };
        let (nets, denied) = list.unwrap_or_default();
        let mut s = state();
        s.nets = merge(if first { &[] } else { &s.nets }, nets);
        (s.wifi, s.wired, s.denied, s.ready) = (on, wired, denied, true);
    } else {
        let on = is_on(RadioKind::Bluetooth);
        let devs = if on == Some(true) { paired() } else { Vec::new() };
        let mut s = state();
        s.found.retain(|f| !devs.iter().any(|d| addr(&d.id) == addr(&f.id)));
        (s.bt, s.devs, s.ready) = (on, devs, true);
    }
}

// ---------------------------------------------------------------- Wi-Fi

/// Run `f` with a WLAN client handle and the first Wi-Fi adapter.
// ponytail: only the first adapter; a second one (USB dongle) is ignored
unsafe fn wlan<T>(f: impl FnOnce(HANDLE, &GUID) -> T) -> Option<T> {
    let (mut version, mut h) = (0u32, HANDLE::default());
    if WlanOpenHandle(2, None, &mut version, &mut h) != 0 { return None }
    let r = interface(h).map(|(g, _)| f(h, &g));
    WlanCloseHandle(h, None);
    r
}

unsafe fn interface(h: HANDLE) -> Option<(GUID, WLAN_INTERFACE_STATE)> {
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    if WlanEnumInterfaces(h, None, &mut list) != 0 || list.is_null() { return None }
    let first = ((*list).dwNumberOfItems > 0).then(|| { let i = &*(*list).InterfaceInfo.as_ptr(); (i.InterfaceGuid, i.isState) });
    WlanFreeMemory(list as *const c_void);
    first
}

fn text_of(w: &[u16]) -> String { String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())]) }

fn lock_of(secured: bool, auth: DOT11_AUTH_ALGORITHM, cipher: DOT11_CIPHER_ALGORITHM) -> Lock {
    let enc = if cipher == DOT11_CIPHER_ALGO_TKIP { "TKIP" } else { "AES" };
    match auth {
        DOT11_AUTH_ALGO_OWE => Lock::Owe,
        DOT11_AUTH_ALGO_RSNA_PSK => Lock::Key("WPA2PSK", enc),
        DOT11_AUTH_ALGO_WPA3_SAE => Lock::Key("WPA3SAE", "AES"),
        DOT11_AUTH_ALGO_WPA_PSK => Lock::Key("WPAPSK", enc),
        _ if !secured => Lock::Open,
        _ => Lock::Other,
    }
}

/// The networks in range, and false; or the saved ones and true when Windows won't tell (it
/// counts the list as reading your location).
unsafe fn networks(h: HANDLE, g: &GUID) -> (Vec<Net>, bool) {
    let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
    let err = WlanGetAvailableNetworkList(h, g, 0, None, &mut list);
    if err == 0 && !list.is_null() {
        let all = std::slice::from_raw_parts((*list).Network.as_ptr(), (*list).dwNumberOfItems as usize);
        let nets = all.iter().filter(|n| n.dot11BssType == dot11_BSS_type_infrastructure).map(|n| {
            let ssid = n.dot11Ssid.ucSSID[..(n.dot11Ssid.uSSIDLength as usize).min(32)].to_vec();
            Net {
                name: net::ssid(n.dot11Ssid.uSSIDLength, &n.dot11Ssid.ucSSID),
                ssid,
                signal: Some(n.wlanSignalQuality.min(100)),
                lock: lock_of(n.bSecurityEnabled.as_bool(), n.dot11DefaultAuthAlgorithm, n.dot11DefaultCipherAlgorithm),
                on: n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
                saved: (n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0).then(|| text_of(&n.strProfileName)),
            }
        }).filter(|n| !n.name.is_empty()).collect(); // hidden networks have no name to show
        WlanFreeMemory(list as *const c_void);
        return (nets, false);
    }
    if err != ERROR_ACCESS_DENIED.0 { return (Vec::new(), false) }
    let mut list: *mut WLAN_PROFILE_INFO_LIST = std::ptr::null_mut();
    if WlanGetProfileList(h, g, None, &mut list) != 0 || list.is_null() { return (Vec::new(), true) }
    let nets = std::slice::from_raw_parts((*list).ProfileInfo.as_ptr(), (*list).dwNumberOfItems as usize).iter().map(|p| {
        let name = text_of(&p.strProfileName);
        Net { ssid: name.clone().into_bytes(), saved: Some(name.clone()), name, signal: None, lock: Lock::Other, on: false }
    }).collect();
    WlanFreeMemory(list as *const c_void);
    (nets, true)
}

/// One row per network (Windows lists it once per profile): known ones stay where they were in
/// `old`, so nothing moves under the mouse; new ones follow, connected, saved, then strongest first.
fn merge(old: &[Net], new: Vec<Net>) -> Vec<Net> {
    let mut out: Vec<Net> = Vec::new();
    for n in new {
        match out.iter_mut().find(|o| o.ssid == n.ssid) {
            Some(o) => {
                o.signal = o.signal.max(n.signal);
                o.on |= n.on;
                if n.saved.is_some() && (o.saved.is_none() || n.on) { (o.saved, o.lock) = (n.saved, n.lock) }
            }
            None => out.push(n),
        }
    }
    out.sort_by_cached_key(|n| {
        let place = old.iter().position(|o| o.ssid == n.ssid).unwrap_or(usize::MAX);
        (place, !n.on, n.saved.is_none(), std::cmp::Reverse(n.signal.map(net::bars)), n.name.to_lowercase())
    });
    out
}

/// A WPA password as Windows takes it: 8 to 63 printable characters, or the key itself as 64 hex digits.
fn valid(pass: &str) -> bool {
    let ascii = pass.chars().all(|c| (' '..='~').contains(&c));
    ascii && ((8..=63).contains(&pass.len()) || pass.len() == 64 && pass.chars().all(|c| c.is_ascii_hexdigit()))
}

fn esc(s: &str) -> String {
    s.chars().map(|c| match c { '&' => "&amp;".into(), '<' => "&lt;".into(), '>' => "&gt;".into(), '"' => "&quot;".into(), '\'' => "&apos;".into(), c => c.to_string() }).collect()
}

/// The profile Windows needs to join a network, called `profile`. None for ones we can't join.
fn profile_xml(n: &Net, profile: &str, pass: &str) -> Option<String> {
    let (auth, enc) = match n.lock { Lock::Open => ("open", "none"), Lock::Owe => ("OWE", "AES"), Lock::Key(a, e) => (a, e), Lock::Other => return None };
    let key = if matches!(n.lock, Lock::Key(..)) {
        let kind = if pass.len() == 64 { "networkKey" } else { "passPhrase" };
        format!("<sharedKey><keyType>{kind}</keyType><protected>false</protected><keyMaterial>{}</keyMaterial></sharedKey>", esc(pass))
    } else { String::new() };
    let hex: String = n.ssid.iter().map(|b| format!("{b:02X}")).collect();
    Some(format!(
        "<?xml version=\"1.0\"?><WLANProfile xmlns=\"http://www.microsoft.com/networking/WLAN/profile/v1\"><name>{}</name>\
         <SSIDConfig><SSID><hex>{hex}</hex></SSID></SSIDConfig><connectionType>ESS</connectionType><connectionMode>auto</connectionMode>\
         <MSM><security><authEncryption><authentication>{auth}</authentication><encryption>{enc}</encryption><useOneX>false</useOneX></authEncryption>\
         {key}</security></MSM></WLANProfile>", esc(profile)))
}

/// Join `n`, with its saved profile or, given a password (or for an open network), a new one.
fn join(n: &Net, pass: Option<&str>) -> std::result::Result<(), &'static str> {
    const FAILED: &str = "Couldn't connect";
    unsafe {
        wlan(|h, g| {
            let profile = n.saved.clone().unwrap_or_else(|| n.name.clone());
            let name = wide(&profile);
            if pass.is_some() || n.saved.is_none() {
                let xml = wide(&profile_xml(n, &profile, pass.unwrap_or("")).ok_or("Use Windows' settings for this network")?);
                let mut why = 0;
                // only this network's own profile may be replaced, never another that happens to share its name
                if WlanSetProfile(h, g, 0, PCWSTR(xml.as_ptr()), PCWSTR::null(), n.saved.is_some(), None, &mut why) != 0 { return Err("Windows didn't accept that") }
            }
            let was_on = interface(h).is_some_and(|(_, s)| s == wlan_interface_state_connected);
            let p = WLAN_CONNECTION_PARAMETERS { wlanConnectionMode: wlan_connection_mode_profile, strProfile: PCWSTR(name.as_ptr()), dot11BssType: dot11_BSS_type_infrastructure, ..zeroed() };
            let ok = WlanConnect(h, g, &p, None) == 0 && joined(h, was_on);
            if ok { return Ok(()) }
            if n.saved.is_none() { WlanDeleteProfile(h, g, PCWSTR(name.as_ptr()), None); } // ours: don't leave a wrong password behind
            Err(if pass.is_some() { "Couldn't connect. Check the password" } else { FAILED })
        }).unwrap_or(Err(FAILED))
    }
}

/// Wait for a connection attempt to end. `leaving`: another network was connected, and still is for a moment.
unsafe fn joined(h: HANDLE, mut leaving: bool) -> bool {
    let (start, mut tried) = (Instant::now(), false);
    while start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
        match interface(h).map(|(_, s)| s) {
            Some(s) if s == wlan_interface_state_connected => if !leaving || start.elapsed() > Duration::from_secs(4) { return true },
            Some(s) if s == wlan_interface_state_disconnected => if tried { return false } else { leaving = false },
            Some(s) if s == wlan_interface_state_disconnecting => leaving = false,
            Some(_) => (tried, leaving) = (true, false),
            None => return false,
        }
    }
    false
}

// ---------------------------------------------------------------- Bluetooth

const CONNECTED: &str = "System.Devices.Aep.IsConnected";
const CONTAINER: &str = "System.Devices.Aep.ContainerId";
const MAJOR: &str = "System.Devices.Aep.Bluetooth.Cod.Major"; // class of device: 1 computer, 2 phone, 4 audio
const PROTOCOLS: [&str; 2] = ["{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}", "{BB7BB05E-5972-42B5-94FC-76EAA7084D49}"]; // classic, low energy

/// The device query WinRT's GetDeviceSelectorFromPairingState gives.
fn selector(protocol: &str, paired: bool) -> HSTRING {
    let (p, i) = if paired { ("True", "False") } else { ("False", "True") };
    format!("System.Devices.DevObjectType:=5 AND System.Devices.Aep.ProtocolId:=\"{protocol}\" AND (System.Devices.Aep.IsPaired:=System.StructuredQueryType.Boolean#{p} OR System.Devices.Aep.Bluetooth.IssueInquiry:=System.StructuredQueryType.Boolean#{i})").into()
}
fn wanted() -> windows::core::Result<windows_collections::IIterable<HSTRING>> {
    Ok(vec![HSTRING::from(CONNECTED), CONTAINER.into(), MAJOR.into()].into())
}

/// The device's address, the end of its id: the same for its classic and low energy halves.
fn addr(id: &str) -> String { id.rsplit('-').next().unwrap_or(id).to_lowercase() }

fn dev(i: &DeviceInformation, audio: &[u128]) -> Option<Dev> {
    fn prop<T: windows::core::RuntimeType + 'static>(i: &DeviceInformation, key: &str) -> Option<T> {
        i.Properties().ok()?.Lookup(&key.into()).ok()?.cast::<IReference<T>>().ok()?.Value().ok()
    }
    let name = i.Name().ok()?.to_string();
    let container = prop::<GUID>(i, CONTAINER).map_or(0, |g| g.to_u128());
    (!name.trim().is_empty()).then(|| Dev {
        id: i.Id().unwrap_or_default().to_string(), name, container,
        on: prop(i, CONNECTED).unwrap_or(false), audio: container != 0 && audio.contains(&container), major: prop(i, MAJOR).unwrap_or(0),
    })
}

fn paired() -> Vec<Dev> {
    let audio: Vec<u128> = unsafe { endpoints() }.into_iter().map(|(c, _)| c).collect();
    let mut out: Vec<Dev> = Vec::new();
    for p in PROTOCOLS {
        let Ok(all) = wanted().and_then(|w| DeviceInformation::FindAllAsyncWithKindAqsFilterAndAdditionalProperties(&selector(p, true), &w, DeviceInformationKind::AssociationEndpoint)?.join()) else { continue };
        for i in all {
            if !i.Pairing().and_then(|p| p.IsPaired()).unwrap_or(false) { continue }
            let Some(d) = dev(&i, &audio) else { continue };
            match out.iter_mut().find(|o| addr(&o.id) == addr(&d.id)) {
                Some(o) => { o.on |= d.on; o.audio |= d.audio }
                None => out.push(d),
            }
        }
    }
    out.sort_by_cached_key(|d| d.name.to_lowercase()); // not by connection: rows stay put
    out
}

/// Sound outputs and inputs, connected or not, by the device they belong to.
unsafe fn endpoints() -> Vec<(u128, IMMDevice)> {
    const CONTAINER_ID: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0x8c7ed206_3f8a_4827_b3ab_ae9e1faefc6c), pid: 2 };
    let Ok(col) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        .and_then(|e| e.EnumAudioEndpoints(eAll, DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_UNPLUGGED.0))) else { return Vec::new() };
    (0..col.GetCount().unwrap_or(0)).filter_map(|i| {
        let d = col.Item(i).ok()?;
        let mut v = d.OpenPropertyStore(STGM_READ).ok()?.GetValue(&CONTAINER_ID).ok()?;
        let inner = &v.Anonymous.Anonymous;
        let id = (inner.vt.0 == 72 && !inner.Anonymous.puuid.is_null()).then(|| (*inner.Anonymous.puuid).to_u128()); // VT_CLSID
        let _ = windows::Win32::System::Com::StructuredStorage::PropVariantClear(&mut v);
        Some((id?, d))
    }).collect()
}

/// The driver's own property calls (ks.h); only the first is used.
#[windows::core::interface("28F54685-06FD-11D2-B27A-00A0C9223196")]
unsafe trait IKsControl: IUnknown {
    fn property(&self, prop: *const KsProperty, len: u32, data: *mut c_void, size: u32, got: *mut u32) -> HRESULT;
}
#[repr(C)]
struct KsProperty { set: GUID, id: u32, flags: u32 }

/// Ask the Bluetooth sound driver to connect or disconnect a headset or speaker, as Windows' own panel does.
unsafe fn audio(container: u128, on: bool) -> bool {
    let Ok(all) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return false };
    let prop = KsProperty { set: GUID::from_u128(0x7fa06c40_b8f6_4c7e_8556_e8c33a12e54d), id: if on { 0 } else { 1 }, flags: 1 }; // KSPROPSETID_BtAudio, one-shot reconnect / disconnect
    let mut any = false;
    for (_, d) in endpoints().into_iter().filter(|(c, _)| *c == container) {
        let ask = || -> windows::core::Result<()> {
            let id = d.Activate::<IDeviceTopology>(CLSCTX_ALL, None)?.GetConnector(0)?.GetDeviceIdConnectedTo()?;
            let filter = all.GetDevice(PCWSTR(id.0));
            CoTaskMemFree(Some(id.0 as *const c_void));
            let mut got = 0;
            filter?.Activate::<IKsControl>(CLSCTX_ALL, None)?.property(&prop, size_of::<KsProperty>() as u32, std::ptr::null_mut(), 0, &mut got).ok()
        };
        any |= ask().is_ok();
    }
    any
}

fn link(d: &Dev, on: bool) -> std::result::Result<(), &'static str> {
    let failed = if on { "Couldn't connect. Is it on and nearby?" } else { "Couldn't disconnect" };
    if !unsafe { audio(d.container, on) } { return Err(failed) }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(300));
        if paired().iter().any(|n| n.id == d.id && n.on == on) { return Ok(()) }
    }
    Err(failed)
}

/// Add a device just seen. Many keep changing their address, so one with a name already there is
/// that device again, at its new address.
// ponytail: two identical speakers show as one until the first is paired
fn add(found: &mut Vec<Dev>, d: Dev) {
    match found.iter_mut().find(|o| o.name == d.name) { Some(o) => *o = d, None => found.push(d) }
}

/// Look for devices to pair for half a minute, or until the panel closes or something is picked.
fn look() {
    let session = SESSION.load(Relaxed);
    {
        let mut s = state();
        if s.looking || s.bt != Some(true) { return }
        s.looking = true;
        s.found.clear();
    }
    job(move || {
        let seen: std::sync::Arc<Mutex<Vec<DeviceInformation>>> = Default::default();
        let publish = |all: &[DeviceInformation]| {
            let mut s = state();
            let mut found: Vec<Dev> = Vec::new();
            for d in all.iter().filter_map(|i| dev(i, &[])) {
                if !s.devs.iter().any(|o| addr(&o.id) == addr(&d.id)) { add(&mut found, d) }
            }
            if found != s.found { s.found = found; drop(s); notify(false) }
        };
        let watch = |p: &str| -> windows::core::Result<DeviceWatcher> {
            let w = DeviceInformation::CreateWatcherWithKindAqsFilterAndAdditionalProperties(&selector(p, false), &wanted()?, DeviceInformationKind::AssociationEndpoint)?;
            let all = seen.clone();
            w.Added(&TypedEventHandler::new(move |_, i: windows::core::Ref<DeviceInformation>| {
                if let (Some(i), Ok(mut all)) = (i.as_ref(), all.lock()) { all.push(i.clone()); publish(&all) }
                Ok(())
            }))?;
            // a name often arrives after the device itself
            let all = seen.clone();
            w.Updated(&TypedEventHandler::new(move |_, u: windows::core::Ref<DeviceInformationUpdate>| {
                if let (Some(u), Ok(all)) = (u.as_ref(), all.lock()) {
                    if let Some(i) = all.iter().find(|i| i.Id() == u.Id()) { let _ = i.Update(u); }
                    publish(&all);
                }
                Ok(())
            }))?;
            let all = seen.clone();
            w.Removed(&TypedEventHandler::new(move |_, u: windows::core::Ref<DeviceInformationUpdate>| {
                if let (Some(u), Ok(mut all)) = (u.as_ref(), all.lock()) { all.retain(|i| i.Id() != u.Id()); publish(&all) }
                Ok(())
            }))?;
            w.Start()?;
            Ok(w)
        };
        let watchers: Vec<_> = PROTOCOLS.iter().filter_map(|p| watch(p).ok()).collect();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) && SESSION.load(Relaxed) == session && state().looking { std::thread::sleep(Duration::from_millis(100)) }
        for w in watchers { let _ = w.Stop(); }
        state().looking = false;
        notify(false);
    });
}

fn pair(id: &str) -> std::result::Result<(), &'static str> {
    const FAILED: &str = "Couldn't pair. Is it in pairing mode?";
    let session = SESSION.load(Relaxed);
    MATCHES.store(false, Relaxed);
    let go = || -> windows::core::Result<DevicePairingResultStatus> {
        let custom = DeviceInformation::CreateFromIdAsync(&id.into())?.join()?.Pairing()?.Custom()?;
        custom.PairingRequested(&TypedEventHandler::new(move |_, a: windows::core::Ref<DevicePairingRequestedEventArgs>| {
            let a = a.ok()?;
            let kind = a.PairingKind()?;
            if kind != DevicePairingKinds::ConfirmOnly {
                let ask = kind == DevicePairingKinds::ConfirmPinMatch;
                state().pin = Some(Pin { code: a.Pin()?.to_string(), ask });
                notify(false);
                // the codes must be compared by a person: without a yes, the pairing is turned down
                let start = Instant::now();
                while ask && !MATCHES.load(Relaxed) {
                    if start.elapsed() > Duration::from_secs(30) || SESSION.load(Relaxed) != session { return Ok(()) }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            a.Accept()
        }))?;
        custom.PairAsync(DevicePairingKinds::ConfirmOnly | DevicePairingKinds::DisplayPin | DevicePairingKinds::ConfirmPinMatch)?.join()?.Status()
    };
    match go() {
        Ok(DevicePairingResultStatus::Paired | DevicePairingResultStatus::AlreadyPaired) => Ok(()),
        _ => Err(FAILED),
    }
}

// ---------------------------------------------------------------- rows and layout

#[derive(Clone, PartialEq, Debug)]
struct Row {
    id: Id,
    glyph: char,
    faint: bool, // the full Wi-Fi fan, faint, behind the lit bars
    lock: bool,
    lit: bool,
    title: String,
    sub: String,
    bad: bool, // `sub` is an error
    open: bool, // picked: shows the button and password box below
    act: Option<&'static str>,
    field: bool,
    need: bool, // nothing to press before the password is typed
}

fn rows(s: &State, page: Page, sel: Option<&Id>) -> Vec<Row> {
    let row = |id: Id, glyph: char, title: &str, sub: &str, act: Option<&'static str>| {
        let busy = s.busy.as_ref().filter(|b| b.0 == id).map(|b| b.1);
        let note = s.note.as_ref().filter(|n| n.0 == id).map(|n| n.1);
        Row {
            open: act.is_some() && sel == Some(&id), sub: busy.or(note).unwrap_or(sub).into(), bad: busy.is_none() && note.is_some(),
            act: act.filter(|_| busy.is_none()), id, glyph, faint: false, lock: false, lit: false, title: title.into(), field: false, need: false,
        }
    };
    let mut out = Vec::new();
    if page == Page::Wifi {
        if s.wired { out.push(Row { lit: true, ..row(Id::Wired, '\u{E839}', "Ethernet", "Connected", None) }) }
        if s.wifi != Some(true) { return out }
        if s.denied { out.push(row(Id::Location, '\u{E81D}', "Can't see nearby networks", "Windows needs Location on for that", Some("Open Location settings"))) }
        for n in &s.nets {
            let id = Id::Net(n.ssid.clone());
            let sub = if n.on { "Connected" } else if n.saved.is_some() { "Saved" } else { match n.lock { Lock::Open => "Open, not encrypted", Lock::Other => "Needs a company sign-in", _ => "Secured" } };
            let act = if n.on { "Disconnect" } else if n.saved.is_none() && n.lock == Lock::Other { "Open Windows settings" } else { "Connect" };
            let r = row(id, n.signal.map_or('\u{E701}', |q| ['\u{E872}', '\u{E873}', '\u{E874}', '\u{E701}'][net::bars(q) as usize - 1]), &n.name, sub, Some(act));
            // a saved network that failed may have a new password: offer to type it
            let field = matches!(n.lock, Lock::Key(..)) && !n.on && (n.saved.is_none() || r.bad) && r.act.is_some();
            out.push(Row { faint: true, lock: !matches!(n.lock, Lock::Open) && n.signal.is_some(), lit: n.on, field, need: field && n.saved.is_none(), ..r });
        }
    } else if s.bt == Some(true) {
        let glyph = |d: &Dev| match d.major { _ if d.audio => '\u{E7F6}', 4 => '\u{E7F6}', 1 => '\u{E7F8}', 2 => '\u{E8EA}', _ => '\u{E702}' };
        for d in &s.devs {
            // only sound devices can be told to connect; the rest do it themselves
            let (sub, act) = match (d.on, d.audio) { (true, true) => ("Connected", Some("Disconnect")), (true, false) => ("Connected", None), (false, true) => ("Not connected", Some("Connect")), _ => ("Connects when you switch it on", None) };
            out.push(Row { lit: d.on, ..row(Id::Dev(d.id.clone()), glyph(d), &d.name, sub, act) });
        }
        out.push(if s.looking { row(Id::Add, '\u{E721}', "Looking for devices\u{2026}", "Put yours in pairing mode", None) } else { row(Id::Add, '\u{E710}', "Add a device", "Headphones, phone, controller\u{2026}", None) });
        for d in &s.found {
            let mut r = row(Id::Dev(d.id.clone()), glyph(d), &d.name, "Not paired", Some("Pair"));
            if let (Some(p), None) = (&s.pin, r.act) {
                r.sub = if p.ask { format!("Does it show {}?", p.code) } else { format!("Type {} on it, then Enter", p.code) };
                r.act = p.ask.then_some("Yes, it matches");
            }
            out.push(r);
        }
    }
    out
}

/// What to say when there are no rows.
fn empty(s: &State, page: Page) -> &'static str {
    match (page, if page == Page::Wifi { s.wifi } else { s.bt }) {
        _ if !s.ready => "",
        (Page::Wifi, None) => "No Wi-Fi adapter",
        (Page::Bluetooth, None) => "No Bluetooth adapter",
        (Page::Wifi, Some(false)) => "Wi-Fi is off",
        (Page::Bluetooth, Some(false)) => "Bluetooth is off",
        _ => "Looking for networks\u{2026}",
    }
}

fn tall(r: &Row) -> i32 { ROW + (r.open && r.field) as i32 * FIELD + (r.open && r.act.is_some()) as i32 * ACT }

/// The first row past the ones that fit in the list from row `top`, and the height they take.
fn fits(h: &[i32], top: usize) -> (usize, i32) {
    let (mut i, mut y) = (top, 0);
    while i < h.len() && y + h[i] <= LIST { y += h[i]; i += 1 }
    (i, y)
}
fn last_top(h: &[i32]) -> usize { (0..h.len()).find(|&t| fits(h, t).0 == h.len()).unwrap_or(0) }
/// The first row to show so that row `sel` is in view, moving as little as possible.
fn reveal(h: &[i32], top: usize, sel: usize) -> usize {
    let mut top = top.min(sel);
    while fits(h, top).0 <= sel && top < sel { top += 1 }
    top
}

// ---------------------------------------------------------------- panel

#[derive(Clone, PartialEq, Debug)]
enum Hit { Back, Power, Row(Id), Act(Id), Eye, More }

struct Ui {
    win: HWND,
    x: i32, // on screen, physical; everything else here is logical
    y: i32,
    page: Page,
    back: Option<(i32, i32)>, // opened from the control center: where that was
    sel: Option<Id>,
    pass: String,
    show: bool, // the password in the clear
    top: usize, // first row in view
    hover: Option<Hit>,
    hits: Vec<(RECT, Hit)>,
}
thread_local!(static UI: RefCell<Option<Ui>> = const { RefCell::new(None) });
fn ui<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

unsafe fn paint(u: &mut Ui) {
    let s = state();
    let rows = rows(&s, u.page, u.sel.as_ref());
    let h: Vec<i32> = rows.iter().map(tall).collect();
    u.top = u.top.min(last_top(&h));
    let (end, used) = fits(&h, u.top);
    let list = if rows.is_empty() { 96 } else { used };
    let blank = if u.page == Page::Wifi && s.wired && s.wifi != Some(true) { 40 } else { 0 }; // "Wi-Fi is off" under Ethernet
    let ht = HEAD + 8 + list + blank + 8 + FOOT;
    let Some(mut k) = Canvas::new(px(W), px(ht)) else { return };
    let dc = k.dc;
    let hov = |h: &Hit| u.hover.as_ref() == Some(h);
    let mut hits: Vec<(RECT, Hit)> = Vec::new();
    let mut hit = |x0: i32, y0: i32, x1: i32, y1: i32, h: Hit| hits.push((RECT { left: x0, top: y0, right: x1, bottom: y1 }, h));
    k.boxed(0, W, 0, ht, 8.0, EDGE, BG);

    let mut x = 20;
    if u.back.is_some() {
        if hov(&Hit::Back) { k.pill(12, 44, 12, 44, 6.0, 0x1f1f1f) }
        label(dc, F_ICON14, 28, 28, "\u{E72B}", FG, true);
        hit(12, 12, 44, 44, Hit::Back);
        x = 54;
    }
    let (title, on) = if u.page == Page::Wifi { ("Wi-Fi", s.wifi) } else { ("Bluetooth", s.bt) };
    label(dc, F_SEARCH, x, 28, title, FG, false);
    if let Some(on) = on {
        prefs::toggle(&mut k, W - 60, 28, on);
        hit(W - 68, 12, W - 12, 44, Hit::Power);
    }
    k.line(0, W, HEAD, 0x202020);

    let mut y = HEAD + 8;
    if rows.is_empty() || blank > 0 {
        label(dc, F_TEXT13, W / 2, if blank > 0 { y + list + 20 } else { y + 48 }, empty(&s, u.page), DIM, true);
    }
    for r in &rows[u.top..end] {
        let (y1, cy) = (y + tall(r), y + ROW / 2);
        let me = Hit::Row(r.id.clone());
        if r.open { k.pill(8, W - 8, y, y1, 6.0, 0x1a1a1a) } else if hov(&me) && (r.act.is_some() || r.id == Id::Add) { k.pill(8, W - 8, y, y1, 6.0, 0x161616) }
        if r.faint { label(dc, F_ICON, 34, cy, "\u{E701}", 0x3a3a3a, true) }
        label(dc, F_ICON, 34, cy, &r.glyph.to_string(), if r.lit { cfg().accent() } else { FG }, true);
        label_fit(dc, F_TEXT13, 60, W - 44, y + 16, &r.title, FG);
        label_fit(dc, F_TEXT11, 60, W - 20, y + 33, &r.sub, if r.bad { BAD } else if r.lit { cfg().accent() } else { DIM });
        if r.lock { label(dc, F_SMALL, W - 28, y + 16, "\u{E72E}", DIM, true) }
        let mut below = y + ROW;
        if r.open && r.field {
            k.boxed(60, W - 20, below, below + 32, 6.0, 0x3a3a3a, 0x0c0c0c);
            let cy = below + 16;
            let shown = if u.show { u.pass.clone() } else { "\u{2022}".repeat(u.pass.len()) };
            let mut tail = shown.as_str(); // its end kept in view
            while text(dc, font(F_TEXT13), 0, tail, 0, false) > W - 20 - 40 - 74 { let mut c = tail.chars(); c.next(); tail = c.as_str() }
            let tw = if tail.is_empty() { 0 } else { text(dc, font(F_TEXT13), 0, tail, 0, false) };
            if u.pass.is_empty() { label_fit(dc, F_TEXT13, 74, W - 60, cy, "Password", DIM) } else { label_fit(dc, F_TEXT13, 70, W - 56, cy, tail, FG) }
            k.pill(70 + tw + 1, 70 + tw + 2, cy - 8, cy + 8, 0.5, cfg().accent());
            label(dc, F_ICON14, W - 38, cy, if u.show { "\u{ED1A}" } else { "\u{E7B3}" }, if hov(&Hit::Eye) { FG } else { DIM }, true);
            hit(W - 54, below, W - 20, below + 32, Hit::Eye);
            below += FIELD;
        }
        if let (true, Some(act)) = (r.open, r.act) {
            let (h, ready) = (Hit::Act(r.id.clone()), !r.field || valid(&u.pass) || (!r.need && u.pass.is_empty()));
            let quiet = act == "Disconnect" || !ready;
            let x0 = W - 20 - text(dc, font(F_TEXT), 0, act, 0, false) - 32;
            k.pill(x0, W - 20, below, below + 32, 6.0, match (quiet, hov(&h) && ready) { (true, false) => 0x2a2a2a, (true, true) => 0x363636, (_, over) => if over { 0x42a0df } else { cfg().accent() } });
            label_fit(dc, F_TEXT, x0 + 16, W - 8, below + 16, act, if !ready { DIM } else if quiet { FG } else { 0 });
            if ready { hit(x0, below, W - 20, below + 32, h) }
        }
        hit(8, y, W - 8, y + ROW, me);
        y = y1;
    }
    if end - u.top < rows.len() {
        let (n, h0) = (rows.len() as i32, HEAD + 8);
        let len = (used * (end - u.top) as i32 / n).max(24);
        let at = h0 + (used - len) * u.top as i32 / last_top(&h).max(1) as i32;
        k.pill(W - 5, W - 2, at, at + len, 1.5, 0x4a4a4a);
    }

    k.line(0, W, ht - FOOT, 0x202020);
    label(dc, F_TEXT, 20, ht - FOOT / 2, if u.page == Page::Wifi { "More Wi-Fi settings" } else { "More Bluetooth settings" }, if hov(&Hit::More) { FG } else { DIM }, false);
    hit(0, ht - FOOT, W, ht, Hit::More);
    drop(s);
    u.hits = hits;
    k.clip_round(8.0);
    k.present(u.win, u.x, u.y);
}

unsafe fn hide(u: &mut Ui) {
    SESSION.fetch_add(1, Relaxed); // stops the threads, and turns down a pairing still waiting for a yes
    (u.sel, u.hover) = (None, None);
    u.pass.clear();
    let _ = ShowWindow(u.win, SW_HIDE);
}

/// Press row `id`'s button.
unsafe fn act(u: &mut Ui, id: Id) {
    let s = state();
    if s.pin.as_ref().is_some_and(|p| p.ask) { return MATCHES.store(true, Relaxed) }
    match &id {
        Id::Location => { drop(s); hide(u); shell("ms-settings:privacy-location") }
        Id::Net(ssid) => {
            let Some(n) = s.nets.iter().find(|n| n.ssid == *ssid).cloned() else { return };
            drop(s);
            if n.on {
                work(id, "Disconnecting\u{2026}", || unsafe { if wlan(|h, g| WlanDisconnect(h, g, None)) == Some(0) { std::thread::sleep(Duration::from_millis(500)); Ok(()) } else { Err("Couldn't disconnect") } });
            } else if n.saved.is_none() && n.lock == Lock::Other {
                hide(u);
                shell("ms-settings:network-wifi");
            } else {
                let pass = std::mem::take(&mut u.pass);
                if n.saved.is_none() && matches!(n.lock, Lock::Key(..)) && !valid(&pass) { u.pass = pass; return }
                work(id, "Connecting\u{2026}", move || join(&n, valid(&pass).then_some(&pass[..])));
            }
        }
        Id::Dev(dev) => {
            let known = s.devs.iter().find(|d| d.id == *dev).cloned();
            drop(s);
            match known {
                Some(d) => work(id, if d.on { "Disconnecting\u{2026}" } else { "Connecting\u{2026}" }, move || link(&d, !d.on)),
                None => {
                    state().looking = false; // searching gets in the way of pairing
                    let dev = dev.clone();
                    work(id, "Pairing\u{2026}", move || pair(&dev));
                }
            }
        }
        Id::Wired | Id::Add => {}
    }
}

/// Pick a row: open it, or close it again.
fn pick_row(u: &mut Ui, id: Id) {
    if id == Id::Add { return look() }
    u.pass.clear();
    u.show = false;
    u.sel = (u.sel.as_ref() != Some(&id)).then_some(id);
    show_sel(u);
}

fn show_sel(u: &mut Ui) {
    let rows = rows(&state(), u.page, u.sel.as_ref());
    let h: Vec<i32> = rows.iter().map(tall).collect();
    if let Some(i) = rows.iter().position(|r| u.sel.as_ref() == Some(&r.id)) { u.top = reveal(&h, u.top, i) }
}

unsafe fn click(u: &mut Ui, h: Hit) {
    match h {
        Hit::Back => {
            let at = u.back;
            hide(u);
            if let Some((right, top)) = at { cc::toggle(right, top) }
            return;
        }
        Hit::More => { hide(u); shell(if u.page == Page::Wifi { "ms-settings:network-wifi" } else { "ms-settings:bluetooth" }); return }
        Hit::Power => {
            let mut s = state();
            let slot = if u.page == Page::Wifi { &mut s.wifi } else { &mut s.bt };
            let on = *slot != Some(true);
            *slot = Some(on); // show it now; reading it back confirms
            if !on { s.nets.clear(); s.devs.clear(); s.found.clear() }
            s.note = None;
            drop(s);
            u.sel = None;
            switch(u.page, on);
        }
        Hit::Row(id) => pick_row(u, id),
        Hit::Act(id) => act(u, id),
        Hit::Eye => u.show = !u.show,
    }
    if IsWindowVisible(u.win).as_bool() { paint(u) }
}

/// Whether the password box is up, taking what's typed.
fn typing(u: &Ui) -> bool { rows(&state(), u.page, u.sel.as_ref()).iter().any(|r| r.open && r.field) }

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = lg_xy(lp); // the mouse in the panel, logical
    let at = |u: &Ui| u.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| h.clone());
    match msg {
        WM_RADIO => {
            ui(|u| {
                if wp.0 == 1 {
                    let done = state().done.take();
                    if done.is_some() && done == u.sel { u.sel = None } // it worked: close its row
                    net::forget();
                }
                if IsWindowVisible(u.win).as_bool() { show_sel(u); paint(u) }
            });
            if wp.0 == 1 { with(|st| { if st.net.is_some() { st.net = Some(net::read()) } repaint_if_changed(st) }); }
        }
        WM_MOUSEMOVE => {
            ui(|u| { let now = at(u); if now != u.hover { u.hover = now; paint(u) } });
            let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut t);
        }
        WM_MOUSELEAVE => { ui(|u| if u.hover.take().is_some() && IsWindowVisible(u.win).as_bool() { paint(u) }); }
        WM_LBUTTONUP => { ui(|u| if let Some(hit) = at(u) { click(u, hit) }); }
        WM_MOUSEWHEEL => {
            // paint() keeps `top` in range
            ui(|u| { u.top = if (wp.0 >> 16) as i16 > 0 { u.top.saturating_sub(1) } else { u.top + 1 }; paint(u) });
        }
        // a WPA password is plain ASCII; control characters are keys below
        WM_CHAR => { if let Some(c) = char::from_u32(wp.0 as u32).filter(|c| (' '..='~').contains(c)) { ui(|u| if typing(u) && u.pass.len() < 64 { u.pass.push(c); paint(u) }); } }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            ui(|u| {
                match VIRTUAL_KEY(wp.0 as u16) {
                    VK_ESCAPE => return hide(u),
                    VK_BACK if ctrl => u.pass.clear(),
                    VK_BACK => { u.pass.pop(); }
                    VK_V if ctrl && typing(u) => { if let Some(t) = search::clipboard() { u.pass = (u.pass.clone() + t.trim()).chars().filter(|c| (' '..='~').contains(c)).take(64).collect() } }
                    k @ (VK_UP | VK_DOWN) => {
                        let ids: Vec<Id> = rows(&state(), u.page, None).into_iter().filter(|r| r.act.is_some()).map(|r| r.id).collect();
                        let i = ids.iter().position(|i| u.sel.as_ref() == Some(i));
                        let to = match i { None => 0, Some(i) if k == VK_UP => i.saturating_sub(1), Some(i) => i + 1 };
                        if let Some(id) = ids.get(to).filter(|id| u.sel.as_ref() != Some(id)) { pick_row(u, id.clone()) }
                    }
                    VK_RETURN => {
                        let Some(Hit::Act(id)) = u.hits.iter().map(|h| &h.1).find(|h| matches!(h, Hit::Act(_))).cloned() else { return };
                        act(u, id);
                    }
                    _ => return,
                }
                if IsWindowVisible(u.win).as_bool() { paint(u) }
            });
        }
        WM_ACTIVATE if wp.0 & 0xffff == 0 => { ui(|u| hide(u)); }
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Open `page` with its top-right corner at screen (right, top), physical, or close the panel if it
/// shows that already. `back`: put the control center back when done.
pub(crate) unsafe fn toggle(page: Page, right: i32, top: i32, back: bool) {
    if UI.with(|u| u.borrow().is_none()) {
        let inst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rbar-radio"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..zeroed() };
        RegisterClassW(&class);
        let Ok(win) = CreateWindowExW(WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("rbar-radio"), w!(""), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None) else { return };
        WIN.store(win.0 as isize, Relaxed);
        UI.with(|u| *u.borrow_mut() = Some(Ui { win, x: 0, y: 0, page, back: None, sel: None, pass: String::new(), show: false, top: 0, hover: None, hits: Vec::new() }));
    }
    ui(|u| {
        if IsWindowVisible(u.win).as_bool() {
            let same = u.page == page;
            hide(u);
            if same { return }
        }
        (u.x, u.y, u.page, u.top) = (right - px(W), top, page, 0);
        u.back = back.then_some((right, top));
        {
            let mut s = state();
            s.note = None;
            s.found.clear();
        }
        let session = SESSION.fetch_add(1, Relaxed) + 1;
        job(move || {
            let live = || SESSION.load(Relaxed) == session;
            for i in 0u32.. {
                // a fresh scan every 16 s; what it finds turns up in the reads after it
                if page == Page::Wifi && i % 8 == 0 { wlan(|h, g| WlanScan(h, g, None, None, None)); }
                read(page, i == 0);
                if !live() { return }
                notify(false);
                for _ in 0..20 { std::thread::sleep(Duration::from_millis(100)); if !live() { return } }
            }
        });
        paint(u); // what we knew last time, until the first read a moment later
        let _ = ShowWindow(u.win, SW_SHOW);
        let _ = SetForegroundWindow(u.win); // so clicking anywhere else closes it
    });
}

/// `toggle` with the panel centred under screen x `cx`, kept on the screen.
pub(crate) unsafe fn toggle_under(page: Page, cx: i32, top: i32) {
    toggle(page, (cx + px(W) / 2).clamp(px(W) + px(4), GetSystemMetrics(SM_CXSCREEN) - px(4)), top, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(name: &str, signal: u32, on: bool, saved: bool) -> Net {
        Net { ssid: name.into(), name: name.into(), signal: Some(signal), lock: Lock::Key("WPA2PSK", "AES"), on, saved: saved.then(|| name.into()) }
    }
    fn device(id: &str, on: bool, audio: bool) -> Dev { Dev { id: id.into(), name: id.into(), on, audio, container: 1, major: 0 } }
    fn all_on() -> State {
        State { wifi: Some(true), bt: Some(true), ready: true, wired: false, nets: vec![], denied: false, devs: vec![], found: vec![], looking: false, busy: None, note: None, done: None, pin: None }
    }

    #[test]
    fn networks_merge_and_stay_put() {
        let names = |v: &[Net]| v.iter().map(|n| n.name.clone()).collect::<Vec<_>>();
        let first = merge(&[], vec![net("weak", 10, false, false), net("strong", 90, false, false), net("home", 40, false, false), net("home", 40, true, true), net("old", 20, false, true)]);
        assert_eq!(names(&first), ["home", "old", "strong", "weak"]);
        assert!(first[0].on && first[0].saved.is_some()); // listed twice by Windows, once per profile
        let later = merge(&first, vec![net("new", 99, false, false), net("weak", 95, false, false), net("strong", 5, true, true), net("home", 50, false, true)]);
        assert_eq!(names(&later), ["home", "strong", "weak", "new"]); // the gone one is dropped, nobody jumps
    }

    #[test]
    fn passwords_and_profiles() {
        for (p, ok) in [("1234567", false), ("12345678", true), ("pass word<&>", true), ("p\u{e4}ssword1", false)] { assert_eq!(valid(p), ok, "{p}") }
        assert!(valid(&"a".repeat(63)) && valid(&"a".repeat(64)) && !valid(&"g".repeat(64)) && !valid(&"a".repeat(65)));
        let mut n = net("Caf\u{e9} <1>", 50, false, false);
        let xml = profile_xml(&n, &n.name, "a<b&c\"d'e").unwrap();
        assert!(xml.contains("<name>Caf\u{e9} &lt;1&gt;</name>") && xml.contains("<hex>436166C3A9203C313E</hex>"));
        assert!(xml.contains("<keyMaterial>a&lt;b&amp;c&quot;d&apos;e</keyMaterial>") && xml.contains("passPhrase"));
        assert!(profile_xml(&n, "n", &"a".repeat(64)).unwrap().contains("networkKey"));
        n.lock = Lock::Open;
        assert!(!profile_xml(&n, "n", "").unwrap().contains("sharedKey"));
        n.lock = Lock::Other;
        assert_eq!(profile_xml(&n, "n", ""), None);
    }

    #[test]
    fn wifi_rows() {
        let mut s = State { nets: vec![net("home", 80, true, true), net("cafe", 40, false, false), net("old", 40, false, true)], ..all_on() };
        let (cafe, old) = (Id::Net("cafe".into()), Id::Net("old".into()));
        let r = rows(&s, Page::Wifi, Some(&cafe));
        assert_eq!((r[0].act, r[0].lit, r[0].open), (Some("Disconnect"), true, false));
        assert!(r[1].open && r[1].field && r[1].need && tall(&r[1]) == ROW + FIELD + ACT); // new: asks for the password
        assert!(!r[2].field && tall(&r[2]) == ROW); // saved: doesn't
        s.note = Some((old.clone(), "no"));
        let r = rows(&s, Page::Wifi, Some(&old));
        assert!(r[2].field && !r[2].need && r[2].bad && r[2].sub == "no"); // saved but refused: lets you type a new one
        s.busy = Some((old.clone(), "Connecting"));
        let r = rows(&s, Page::Wifi, Some(&old));
        assert!(r[2].act.is_none() && !r[2].field && !r[2].bad && r[2].sub == "Connecting");
        (s.wifi, s.wired) = (Some(false), true);
        assert_eq!(rows(&s, Page::Wifi, None).len(), 1); // Ethernet alone
        assert_eq!(empty(&s, Page::Wifi), "Wi-Fi is off");
    }

    #[test]
    fn bluetooth_rows() {
        let mut s = State { devs: vec![device("buds", false, true), device("pad", false, false)], found: vec![device("phone", false, false)], ..all_on() };
        let acts = |s: &State| rows(s, Page::Bluetooth, None).iter().map(|r| r.act).collect::<Vec<_>>();
        assert_eq!(acts(&s), [Some("Connect"), None, None, Some("Pair")]); // buds, pad, Add, phone
        s.busy = Some((Id::Dev("phone".into()), "Pairing"));
        assert_eq!(acts(&s)[3], None);
        s.pin = Some(Pin { code: "123456".into(), ask: true });
        let r = rows(&s, Page::Bluetooth, None).remove(3);
        assert!(r.act == Some("Yes, it matches") && r.sub.contains("123456"));
        assert!(rows(&s, Page::Bluetooth, None)[0].sub == "Not connected"); // the code is on the phone's row only
        s.pin = Some(Pin { code: "0000".into(), ask: false });
        assert_eq!(acts(&s)[3], None);
        assert_eq!(addr("Bluetooth#Bluetooth00:11-AA:bb"), addr("BluetoothLE#BluetoothLE00:11-aa:BB"));
    }

    #[test]
    fn a_new_address_is_not_a_new_device() {
        let mut found = Vec::new();
        for (id, name) in [("1", "buds"), ("2", "phone"), ("3", "buds")] { add(&mut found, Dev { name: name.into(), ..device(id, false, false) }) }
        assert_eq!(found.iter().map(|d| (&d.id[..], &d.name[..])).collect::<Vec<_>>(), [("3", "buds"), ("2", "phone")]);
    }

    #[test]
    fn list_scrolls_by_whole_rows() {
        let mut h = vec![ROW; 20];
        assert_eq!(fits(&h, 0), (8, 384));
        assert_eq!((last_top(&h), fits(&h, last_top(&h)).0), (12, 20));
        assert_eq!((last_top(&h[..5]), last_top(&[])), (0, 0));
        assert_eq!((reveal(&h, 5, 2), reveal(&h, 0, 3), reveal(&h, 0, 8)), (2, 0, 1));
        h[8] = ROW + FIELD + ACT; // opened: in view down to its button
        let top = reveal(&h, 0, 8);
        assert!(fits(&h, top).0 > 8 && fits(&h, top - 1).0 <= 8);
    }

    /// The control center and its panels for a minute and a half, on their own, away from the bar:
    /// cargo test -- --ignored try_panels
    #[test]
    #[ignore]
    fn try_panels() {
        unsafe {
            init_scale();
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            init_fonts();
            cc::toggle(GetSystemMetrics(SM_CXSCREEN) - px(8), px(H + 8));
            let (start, mut m) = (Instant::now(), MSG::default());
            while start.elapsed() < Duration::from_secs(90) {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() { let _ = TranslateMessage(&m); DispatchMessageW(&m); }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// Windows takes the profiles we write. Adds and removes one for a network that doesn't exist:
    /// cargo test -- --ignored windows_accepts
    #[test]
    #[ignore]
    fn windows_accepts_profiles() {
        for lock in [Lock::Open, Lock::Owe, Lock::Key("WPA2PSK", "AES"), Lock::Key("WPA3SAE", "AES"), Lock::Key("WPAPSK", "TKIP")] {
            let n = Net { lock, ..net("rbar test <&> \u{e9}", 50, false, false) };
            let xml = wide(&profile_xml(&n, &n.name, "pass <&> \"word'").unwrap());
            let (mut why, name) = (0, wide(&n.name));
            let r = unsafe { wlan(|h, g| (WlanSetProfile(h, g, 0, PCWSTR(xml.as_ptr()), PCWSTR::null(), false, None, &mut why), WlanDeleteProfile(h, g, PCWSTR(name.as_ptr()), None))) };
            assert_eq!(r, Some((0, 0)), "{lock:?} reason {why}");
        }
    }
}
