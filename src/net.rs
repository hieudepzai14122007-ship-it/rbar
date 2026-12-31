//! Network plugin: how the machine is connected, read on the bar's 2-second tick. A wired adapter
//! wins over Wi-Fi (Windows routes over it first); Wi-Fi name and signal come from the WLAN service,
//! "no internet" from the same NCSI probe that drives Windows' own network icon.

use super::*;
use windows::Win32::{
    NetworkManagement::{
        IpHelper::{FreeMibTable, GetIfTable2, GetNetworkConnectivityHint, IF_TYPE_ETHERNET_CSMACD, MIB_IF_TABLE2},
        Ndis::IfOperStatusUp,
        WiFi::*,
    },
    Networking::WinSock::{
        NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintInternetAccess, NetworkConnectivityLevelHintLocalAccess,
        NetworkConnectivityLevelHintNone, NL_NETWORK_CONNECTIVITY_HINT, NL_NETWORK_CONNECTIVITY_LEVEL_HINT,
    },
};
use std::time::Instant;

#[derive(Clone, PartialEq, Debug)]
pub(crate) enum Link {
    Offline,
    Wired,
    /// Online through something that is neither wired nor Wi-Fi (cellular, a USB modem...).
    Other,
    /// `name` empty when Windows won't say (no location access on 24H2+); `signal` 0-100, None when
    /// the connection query was refused outright.
    Wifi { name: String, signal: Option<u32> },
}

#[derive(Clone, PartialEq, Debug)]
pub(crate) struct Net { pub link: Link, pub internet: bool }

const DIM: u32 = 0x4a4a4a; // the unlit bars behind the Wi-Fi glyph
const WARN: u32 = 0xf9c74f;

// ---------------------------------------------------------------- pure helpers

/// Signal quality (0-100) as Wi-Fi bars, 1-4: connected always shows at least one.
pub(crate) fn bars(q: u32) -> u32 { (q.min(100) / 25 + 1).min(4) }

/// An SSID as text: the first `len` of its 32 bytes, as UTF-8 (lossy). Control characters don't
/// count, so a zeroed SSID (what Windows hands out without location access) gives "": unknown.
pub(crate) fn ssid(len: u32, bytes: &[u8; 32]) -> String {
    let s = String::from_utf8_lossy(&bytes[..(len as usize).min(32)]);
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

/// (glyph drawn dim behind, glyph, its colour). Segoe Fluent Icons glyphs share one width, so the
/// lit Wi-Fi bars (Wifi1-3, Wifi) sit on the full fan, as in Windows' own icon; WifiWarning0-4
/// and EthernetWarning are the "no internet" versions.
pub(crate) fn icon(n: &Net) -> (Option<char>, char, u32) {
    match (&n.link, n.internet) {
        (Link::Offline, _) => (None, '\u{F384}', MUTED), // NetworkOffline: globe, crossed out
        (Link::Wired, true) => (None, '\u{E839}', ICON),
        (Link::Wired, false) => (None, '\u{EB56}', WARN),
        (Link::Other, internet) => (None, '\u{E774}', if internet { ICON } else { WARN }), // Globe
        (Link::Wifi { signal, .. }, internet) => {
            let b = signal.map_or(4, bars); // unknown signal: plain Wi-Fi icon
            if internet {
                (Some('\u{E701}'), ['\u{E872}', '\u{E873}', '\u{E874}', '\u{E701}'][b as usize - 1], ICON)
            } else {
                (Some('\u{EB5F}'), char::from_u32(0xEB5F + b).unwrap_or('\u{EB63}'), WARN)
            }
        }
    }
}

/// The name shown after the icon when names are on: the SSID, or what kind of link it is.
pub(crate) fn label(n: &Net) -> String {
    match &n.link {
        Link::Wifi { name, .. } if !name.is_empty() => fit(name, 24),
        Link::Wifi { .. } => "Wi-Fi".into(),
        Link::Wired => "Ethernet".into(),
        Link::Other => "Connected".into(),
        Link::Offline => "Offline".into(),
    }
}

/// The bar segment: the icon, and the name after it when `named`.
pub(crate) fn seg(n: &Net, named: bool) -> Seg {
    let (back, glyph, color) = icon(n);
    let mut parts: Vec<Part> = back.map(|b| part(F_ICON, b, DIM, OVER)).into_iter().collect();
    parts.push(part(F_ICON, glyph, color, if named { 6 } else { 0 }));
    if named { parts.push(part(F_TEXT, label(n), FG, 0)) }
    Seg { kind: Kind::Network, pad: 6, parts }
}

// ---------------------------------------------------------------- reading it

/// Our WLAN client handle, opened on first use and kept for the life of the process (0: not yet).
static WLAN: AtomicIsize = AtomicIsize::new(0);

/// Windows 11 24H2+ counts the connection query (name and signal) as reading your location: a
/// one-time prompt, then an entry under "recent location activity" and the location icon while it
/// keeps happening. So it isn't asked on every tick: again after REQUERY, at once when the
/// connection changes, and only after RETRY once refused (location access may be turned on later).
// ponytail: polls rather than subscribing to WlanRegisterNotification; the name and signal lag up
// to REQUERY when roaming between networks without disconnecting.
const REQUERY: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(600);
struct Asked { iface: GUID, at: Instant, refused: bool, link: Link }
thread_local!(static ASKED: RefCell<Option<Asked>> = const { RefCell::new(None) });

/// The last answer for interface `iface` while it is still fresh enough to reuse.
fn reuse(a: &Asked, iface: &GUID, now: Instant) -> bool {
    a.iface == *iface && now.duration_since(a.at) < if a.refused { RETRY } else { REQUERY }
}

/// A physical wired adapter that is up.
// ponytail: trusts the adapter's "hardware" flag; a virtual NIC that claims to be hardware and is
// always up (some VM host-only adapters) would read as Ethernet. Check the default route if it bites.
pub(crate) unsafe fn wired() -> bool {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if GetIfTable2(&mut table).is_err() { return false }
    let t = &*table;
    let up = std::slice::from_raw_parts(t.Table.as_ptr(), t.NumEntries as usize).iter().any(|r| {
        let flags = r.InterfaceAndOperStatusFlags._bitfield; // hardware, not a filter layer (as in sample_stats)
        flags & 1 != 0 && flags & 2 == 0 && r.Type == IF_TYPE_ETHERNET_CSMACD && r.OperStatus == IfOperStatusUp
    });
    FreeMibTable(table as *const c_void);
    up
}

/// Ask Windows for the connection again next time: it was just changed.
pub(crate) fn forget() { ASKED.with(|a| *a.borrow_mut() = None) }

/// The connected Wi-Fi interface's network, if any. On Windows 11 24H2+ a desktop app without
/// location access gets the connection query refused, or the SSID zeroed: then it's still Wi-Fi,
/// just without a name (and without a signal when refused).
unsafe fn wifi() -> Option<Link> {
    let h = match WLAN.load(Relaxed) {
        0 => {
            let (mut version, mut h) = (0u32, HANDLE::default());
            if WlanOpenHandle(2, None, &mut version, &mut h) != 0 { return None } // no WLAN service
            WLAN.store(h.0 as isize, Relaxed);
            h
        }
        raw => HANDLE(raw as *mut c_void),
    };
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    if WlanEnumInterfaces(h, None, &mut list) != 0 || list.is_null() {
        // the WLAN service restarted (our handle went stale) or stopped: open a fresh one next time
        WlanCloseHandle(h, None);
        WLAN.store(0, Relaxed);
        return None;
    }
    let l = &*list;
    let ifs = std::slice::from_raw_parts(l.InterfaceInfo.as_ptr(), l.dwNumberOfItems as usize);
    let link = ifs.iter().find(|i| i.isState == wlan_interface_state_connected).map(|i| {
        let now = Instant::now();
        let kept = ASKED.with(|a| a.borrow().as_ref().filter(|a| reuse(a, &i.InterfaceGuid, now)).map(|a| a.link.clone()));
        if let Some(link) = kept { return link }
        let (mut size, mut data) = (0u32, std::ptr::null_mut::<c_void>());
        let mut link = Link::Wifi { name: String::new(), signal: None };
        let err = WlanQueryInterface(h, &i.InterfaceGuid, wlan_intf_opcode_current_connection, None, &mut size, &mut data, None);
        if err == 0 && !data.is_null() {
            if size as usize >= size_of::<WLAN_CONNECTION_ATTRIBUTES>() {
                let a = &(*(data as *const WLAN_CONNECTION_ATTRIBUTES)).wlanAssociationAttributes;
                link = Link::Wifi { name: ssid(a.dot11Ssid.uSSIDLength, &a.dot11Ssid.ucSSID), signal: Some(a.wlanSignalQuality.min(100)) };
            }
            WlanFreeMemory(data);
        }
        let refused = err == ERROR_ACCESS_DENIED.0;
        ASKED.with(|a| *a.borrow_mut() = Some(Asked { iface: i.InterfaceGuid, at: now, refused, link: link.clone() }));
        link
    });
    if link.is_none() { ASKED.with(|a| *a.borrow_mut() = None) } // disconnected: ask afresh on the next connection
    WlanFreeMemory(list as *const c_void);
    link
}

/// Windows' connectivity probe (the one behind its own network icon); None if it can't be asked.
unsafe fn connectivity() -> Option<NL_NETWORK_CONNECTIVITY_LEVEL_HINT> {
    let mut hint = NL_NETWORK_CONNECTIVITY_HINT::default();
    GetNetworkConnectivityHint(&mut hint).is_ok().then_some(hint.ConnectivityLevel)
}

/// The state from what was found: a wired or Wi-Fi link, and the connectivity level. "None" (linked
/// but no IP, e.g. DHCP failed), local-only and captive portal are "no internet"; unknown or
/// unavailable counts as online. With neither link but internet all the same, it's some other link.
fn decide(wired: bool, wifi: Option<Link>, level: Option<NL_NETWORK_CONNECTIVITY_LEVEL_HINT>) -> Net {
    let limited = [NetworkConnectivityLevelHintNone, NetworkConnectivityLevelHintLocalAccess, NetworkConnectivityLevelHintConstrainedInternetAccess];
    let online = level.is_none_or(|l| !limited.contains(&l));
    let other = level.is_some_and(|l| l == NetworkConnectivityLevelHintInternetAccess || l == NetworkConnectivityLevelHintConstrainedInternetAccess);
    let link = if wired { Link::Wired } else { wifi.unwrap_or(if other { Link::Other } else { Link::Offline }) };
    Net { internet: link == Link::Offline || online, link }
}

/// The current state: one interface table read, plus a few calls to the WLAN service when not wired.
pub(crate) unsafe fn read() -> Net {
    let wired = wired();
    decide(wired, if wired { None } else { wifi() }, connectivity())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wifi(name: &str, signal: Option<u32>, internet: bool) -> Net {
        Net { link: Link::Wifi { name: name.into(), signal }, internet }
    }

    #[test]
    fn link_and_internet() {
        use windows::Win32::Networking::WinSock::NetworkConnectivityLevelHintUnknown as Unknown;
        let (net, local, none, portal) = (NetworkConnectivityLevelHintInternetAccess, NetworkConnectivityLevelHintLocalAccess, NetworkConnectivityLevelHintNone, NetworkConnectivityLevelHintConstrainedInternetAccess);
        let w = || Some(Link::Wifi { name: "a".into(), signal: Some(80) });
        assert_eq!(decide(true, None, Some(net)), Net { link: Link::Wired, internet: true });
        assert!(!decide(false, w(), Some(local)).internet);
        assert!(!decide(false, w(), Some(none)).internet); // Wi-Fi up, no IP
        assert!(decide(false, w(), Some(Unknown)).internet); // not probed yet: don't warn
        assert!(decide(false, w(), None).internet);
        assert_eq!(decide(false, None, Some(net)), Net { link: Link::Other, internet: true }); // cellular
        assert_eq!(decide(false, None, Some(portal)), Net { link: Link::Other, internet: false });
        assert_eq!(decide(false, None, Some(none)), Net { link: Link::Offline, internet: true }); // offline: no warning on top
        assert_eq!(decide(false, None, None).link, Link::Offline);
    }

    #[test]
    fn wifi_query_is_not_repeated_every_tick() {
        let (now, g) = (Instant::now(), GUID::from_u128(1));
        let asked = |secs: u64, refused| Asked { iface: g, at: now - Duration::from_secs(secs), refused, link: Link::Offline };
        assert!(reuse(&asked(5, false), &g, now));
        assert!(!reuse(&asked(31, false), &g, now)); // signal refreshed every 30 s
        assert!(!reuse(&asked(5, false), &GUID::from_u128(2), now)); // another adapter
        assert!(reuse(&asked(300, true), &g, now)); // refused: not asked again for 10 minutes
        assert!(!reuse(&asked(601, true), &g, now));
    }

    #[test]
    fn signal_bars() {
        assert_eq!([0, 24, 25, 49, 50, 74, 75, 100, 250].map(bars), [1, 1, 2, 2, 3, 3, 4, 4, 4]);
    }

    #[test]
    fn ssid_bytes() {
        let mut b = [0u8; 32];
        b[..8].copy_from_slice("Café 5G".as_bytes());
        assert_eq!(ssid(8, &b), "Café 5G"); // length counts bytes, not chars
        assert_eq!(ssid(4, &b), "Caf\u{FFFD}"); // cut inside a character
        assert_eq!(ssid(0, &b), "");
        assert_eq!(ssid(32, &[0; 32]), ""); // zeroed (no location access): unknown
        assert_eq!(ssid(99, &[b'x'; 32]), "x".repeat(32)); // bad length is clamped
    }

    #[test]
    fn icons_follow_the_state() {
        assert_eq!(icon(&wifi("a", Some(10), true)), (Some('\u{E701}'), '\u{E872}', ICON));
        assert_eq!(icon(&wifi("a", Some(60), true)).1, '\u{E874}');
        assert_eq!(icon(&wifi("a", Some(90), true)).1, '\u{E701}');
        assert_eq!(icon(&wifi("", None, true)).1, '\u{E701}'); // query refused: plain Wi-Fi
        assert_eq!(icon(&wifi("a", Some(30), false)), (Some('\u{EB5F}'), '\u{EB61}', WARN));
        assert_eq!(icon(&wifi("a", None, false)).1, '\u{EB63}');
        assert_eq!(icon(&Net { link: Link::Wired, internet: true }), (None, '\u{E839}', ICON));
        assert_eq!(icon(&Net { link: Link::Wired, internet: false }).1, '\u{EB56}');
        assert_eq!(icon(&Net { link: Link::Offline, internet: true }).1, '\u{F384}');
        assert_eq!(icon(&Net { link: Link::Other, internet: true }), (None, '\u{E774}', ICON));
        assert_eq!(icon(&Net { link: Link::Other, internet: false }).2, WARN);
    }

    #[test]
    fn segment_text() {
        let texts = |n: &Net, named| seg(n, named).parts.into_iter().map(|p| p.text).collect::<Vec<_>>();
        assert_eq!(texts(&wifi("Home", Some(80), true), false), ["\u{E701}", "\u{E701}"]); // fan + bars, no name
        assert_eq!(texts(&wifi("Home", Some(80), true), true)[2], "Home");
        assert_eq!(texts(&wifi("", Some(80), true), true)[2], "Wi-Fi"); // name unknown
        assert_eq!(texts(&wifi(&"n".repeat(40), Some(80), true), true)[2].chars().count(), 24);
        assert_eq!(texts(&Net { link: Link::Wired, internet: true }, true), ["\u{E839}", "Ethernet"]);
        assert_eq!(texts(&Net { link: Link::Offline, internet: true }, true), ["\u{F384}", "Offline"]);
        assert_eq!(seg(&wifi("a", None, true), false).parts[0].gap, OVER); // drawn under the next glyph
    }
}
