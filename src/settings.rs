//! settings.json in %APPDATA%\rbar: which plugins sit on each island, in order, and their options.
//! Missing keys take defaults; the bar reloads the file whenever it changes on disk.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering::Relaxed}, LazyLock, Mutex, RwLock, RwLockReadGuard},
    time::SystemTime,
};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Settings {
    pub left: Vec<String>,
    pub right: Vec<String>,
    pub accent: String,
    /// Slide the bar away until the mouse touches the top of the screen.
    pub autohide: bool,
    pub plugins: Plugins,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Plugins {
    pub launcher: Launcher,
    pub wallpaper: Wallpaper,
    pub quota: Quota,
    pub clock: Clock,
    pub network: Network,
    /// Script plugins by name; on the bar as "script:<name>".
    pub scripts: BTreeMap<String, Script>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Launcher { pub hotkey: String }
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Wallpaper { pub dir: String, pub hotkey: String }
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Quota { pub script: String }
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Clock { pub h24: bool, pub date: bool }
/// `name`: the Wi-Fi name (or "Ethernet") after the icon.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub(crate) struct Network { pub name: bool }
/// Runs `cmd` every `every` seconds and shows the first line it prints; a click runs `click`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub(crate) struct Script { pub cmd: String, pub every: u64, pub click: String }

impl Default for Settings {
    fn default() -> Self {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Settings {
            left: ids(&["launcher", "workspaces", "taskbar"]),
            right: ids(&["media", "lang", "tray", "wallpaper", "network", "battery", "volume", "clock", "control"]),
            accent: "#4cc2ff".into(),
            autohide: false,
            plugins: Plugins::default(),
        }
    }
}
impl Default for Plugins {
    fn default() -> Self {
        Plugins {
            launcher: Launcher { hotkey: "Alt+Space".into() },
            wallpaper: Wallpaper { dir: format!(r"{}\Pictures", std::env::var("USERPROFILE").unwrap_or_default()), hotkey: "Alt+E".into() },
            quota: Quota { script: String::new() },
            clock: Clock::default(),
            network: Network::default(),
            scripts: BTreeMap::new(),
        }
    }
}
impl Default for Launcher { fn default() -> Self { Plugins::default().launcher } }
impl Default for Wallpaper { fn default() -> Self { Plugins::default().wallpaper } }
impl Default for Quota { fn default() -> Self { Plugins::default().quota } }
impl Default for Clock { fn default() -> Self { Clock { h24: true, date: false } } }
impl Default for Script { fn default() -> Self { Script { cmd: String::new(), every: 60, click: String::new() } } }

impl Settings {
    pub fn has(&self, id: &str) -> bool { self.left.iter().chain(&self.right).any(|p| p == id) }
    pub fn accent(&self) -> u32 { hex(&self.accent).unwrap_or(0x4cc2ff) }
}

/// "#4cc2ff" -> 0x4cc2ff
fn hex(s: &str) -> Option<u32> {
    let s = s.strip_prefix('#')?;
    (s.len() == 6).then(|| u32::from_str_radix(s, 16).ok()).flatten()
}

static CFG: LazyLock<RwLock<Settings>> = LazyLock::new(|| RwLock::new(Settings::default()));
static SEEN: Mutex<Option<SystemTime>> = Mutex::new(None);
/// settings.json on disk doesn't parse (we run on the defaults or the last good settings meanwhile).
static BROKEN: AtomicBool = AtomicBool::new(false);

/// The current settings. Don't hold the guard across a call to `update`.
pub(crate) fn cfg() -> RwLockReadGuard<'static, Settings> { CFG.read().unwrap_or_else(|e| e.into_inner()) }

fn appdata(name: &str) -> PathBuf { PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("rbar").join(name) }
pub(crate) fn file() -> PathBuf { appdata("settings.json") }
/// Where a settings.json that doesn't parse is kept before rbar writes a new one.
pub(crate) fn broken_copy() -> PathBuf { appdata("settings.json.broken") }
/// True while settings.json can't be read: the next save keeps it as `broken_copy()` first.
pub(crate) fn broken() -> bool { BROKEN.load(Relaxed) }
/// Where "Sys Stats on" used to be remembered, before settings.json.
fn old_stats_marker() -> PathBuf { PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("rbar-sysstats") }

fn modified() -> Option<SystemTime> { file().metadata().and_then(|m| m.modified()).ok() }

/// Parse settings.json; anything unreadable falls back to the defaults (the file is left alone).
fn parse(text: &str) -> Settings { serde_json::from_str(text).unwrap_or_default() }
fn parses(text: &str) -> bool { serde_json::from_str::<Settings>(text).is_ok() }

/// Read the file, creating it with the defaults (and the old Sys Stats marker folded in) if missing.
pub(crate) fn load() {
    let s = match std::fs::read_to_string(file()) {
        Ok(text) => {
            BROKEN.store(!parses(&text), Relaxed);
            parse(&text)
        }
        Err(_) => {
            let mut s = Settings::default();
            if old_stats_marker().exists() {
                s.right.insert(0, "stats".into());
                let _ = std::fs::remove_file(old_stats_marker());
            }
            write(&s);
            s
        }
    };
    *CFG.write().unwrap_or_else(|e| e.into_inner()) = s;
    *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = modified();
}

/// Reload if the file changed since we last read or wrote it. True when it did.
pub(crate) fn reload_if_changed() -> bool {
    let now = modified();
    if now == *SEEN.lock().unwrap_or_else(|e| e.into_inner()) { return false }
    // A typo mid-edit, or an editor's half-written save: keep the settings we have (not the defaults).
    // True all the same, so the settings window shows the file can't be read.
    if std::fs::read_to_string(file()).is_ok_and(|text| !parses(&text)) {
        *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = now;
        return !BROKEN.swap(true, Relaxed);
    }
    let (before, was_broken) = (cfg().clone(), broken());
    load();
    // fixed back to the same settings still counts: the settings window's warning has to go
    *cfg() != before || was_broken
}

fn write(s: &Settings) {
    let _ = std::fs::create_dir_all(file().parent().unwrap_or(&file()));
    // never write over a file the user is still fixing: keep their version next to it
    if BROKEN.swap(false, Relaxed) { let _ = std::fs::copy(file(), broken_copy()); }
    if let Ok(text) = serde_json::to_string_pretty(s) { let _ = std::fs::write(file(), text); }
}

/// Change the settings and save them.
pub(crate) fn update(f: impl FnOnce(&mut Settings)) {
    let mut g = CFG.write().unwrap_or_else(|e| e.into_inner());
    f(&mut g);
    write(&g);
    *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = modified();
}

/// "Alt+E", "Ctrl+Shift+F5", "Win+Space" -> (MOD_* bits, virtual key). None if it doesn't parse.
pub(crate) fn hotkey(s: &str) -> Option<(u32, u32)> {
    let (mut mods, mut vk) = (0u32, None);
    for k in s.split('+').map(|k| k.trim().to_ascii_lowercase()) {
        match k.as_str() {
            "alt" => mods |= 0x1,
            "ctrl" | "control" => mods |= 0x2,
            "shift" => mods |= 0x4,
            "win" => mods |= 0x8,
            "space" => vk = Some(0x20),
            "enter" => vk = Some(0x0D),
            "tab" => vk = Some(0x09),
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => vk = Some(k.as_bytes()[0].to_ascii_uppercase() as u32),
            k if k.starts_with('f') => match k[1..].parse::<u32>() {
                Ok(n @ 1..=24) => vk = Some(0x6F + n),
                _ => return None,
            },
            _ => return None,
        }
    }
    vk.map(|vk| (mods, vk))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_take_defaults() {
        assert_eq!(parse("{}"), Settings::default());
        let s = parse(r#"{"right":["clock"],"plugins":{"clock":{"h24":false}},"unknown":1}"#);
        assert_eq!(s.right, ["clock"]);
        assert!(!s.plugins.clock.h24 && !s.plugins.clock.date);
        assert_eq!(s.plugins.wallpaper, Wallpaper::default()); // sibling plugin untouched
        assert!(!s.plugins.network.name);
        assert!(parse(r#"{"plugins":{"network":{"name":true}}}"#).plugins.network.name);
        assert_eq!(s.left, Settings::default().left);
        assert!(!s.autohide && parse(r#"{"autohide":true}"#).autohide);
        assert_eq!(parse("not json"), Settings::default());
        assert!(!parses("not json") && !parses("") && !parses(r#"{"plugins":{"clock":{"h24":"yes"}}}"#)); // wrong type
        assert!(parses("{}") && parses(r#"{"left":[],"unknown":1}"#));
        let s = parse(r#"{"plugins":{"scripts":{"w":{"cmd":"echo hi"}}}}"#);
        assert_eq!(s.plugins.scripts["w"], Script { cmd: "echo hi".into(), every: 60, click: String::new() });
    }

    #[test]
    fn defaults_cover_every_plugin_but_stats_and_quota() {
        let s = Settings::default();
        assert!(crate::prefs::PLUGINS.iter().all(|p| s.has(p.0) == !matches!(p.0, "stats" | "quota")));
        // nothing machine-specific in the defaults
        assert!(s.plugins.quota.script.is_empty());
        assert!(s.plugins.wallpaper.dir.ends_with(r"\Pictures"));
        assert_eq!(s.accent(), 0x4cc2ff);
        assert_eq!(Settings { accent: "nope".into(), ..s }.accent(), 0x4cc2ff);
    }

    #[test]
    fn hotkeys() {
        assert_eq!(hotkey("Alt+E"), Some((1, 0x45)));
        assert_eq!(hotkey("alt + space"), Some((1, 0x20)));
        assert_eq!(hotkey("Ctrl+Shift+F5"), Some((6, 0x74)));
        assert_eq!(hotkey("Win+3"), Some((8, 0x33)));
        assert_eq!(hotkey("Alt"), None);
        assert_eq!(hotkey("Alt+Banana"), None);
        assert_eq!(hotkey(""), None);
    }
}
