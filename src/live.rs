//! Live wallpapers in the gallery. frame-rust (github.com/aliumutidiz/frame-rust) plays them behind
//! the icons; rbar lists the ones it can play and tells it which to show. frame-rust takes no
//! commands from outside and only reads its settings at startup, so a change is: quit it, edit its
//! settings.json, start it again in the tray.
// ponytail: only the per-user install, wallpapers that are folders with a project.json, and the same
// one on every display. Single videos and one wallpaper per display stay in frame-rust's own window.

use super::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn under(var: &str, path: &str) -> PathBuf { PathBuf::from(std::env::var(var).unwrap_or_default()).join(path) }
fn exe() -> PathBuf { under("LOCALAPPDATA", r"Programs\frame-rust\frame-rust.exe") }
fn file() -> PathBuf { under("APPDATA", r"frame-rust\settings.json") }

/// A JSON object from disk, with or without a byte order mark.
fn object(p: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok().filter(Value::is_object)
}

/// frame-rust's settings; None when the file is there but can't be read, so it's never written over.
fn settings() -> Option<Value> { if file().exists() { object(&file()) } else { Some(json!({})) } }

fn save(s: &Value) -> std::io::Result<()> {
    let tmp = file().with_extension("json.rbar");
    std::fs::create_dir_all(under("APPDATA", "frame-rust"))?;
    std::fs::write(&tmp, format!("{s:#}"))?;
    std::fs::rename(tmp, file())
}

fn is_live(dir: &Path) -> bool { dir.join("project.json").is_file() }

/// The live wallpapers right inside `root`. A dot marks an import frame-rust is still unpacking.
fn inside(root: PathBuf) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.')).map(|e| e.path()).filter(|p| is_live(p)).collect();
    v.sort();
    v
}

/// Every live wallpaper: frame-rust's library, and folders put in rbar's wallpaper folder.
pub(crate) fn list() -> Vec<PathBuf> {
    if !exe().is_file() { return Vec::new() }
    let s = settings().unwrap_or_default();
    let paths = |key: &str| s[key].as_array().into_iter().flatten().filter_map(|p| p.as_str()).map(PathBuf::from).collect::<Vec<_>>();
    let mut roots = vec![under("LOCALAPPDATA", r"frame-rust\downloads"), under("LOCALAPPDATA", r"frame-rust\catalog"), PathBuf::from(&cfg().plugins.wallpaper.dir)];
    roots.extend(paths("extra_library_dirs"));
    let mut v: Vec<PathBuf> = roots.into_iter().flat_map(inside).chain(paths("imported_wallpapers").into_iter().filter(|p| is_live(p))).collect();
    let mut seen = std::collections::HashSet::new();
    v.retain(|p| seen.insert(p.to_string_lossy().to_lowercase()));
    v
}

/// The picture that stands for a gallery entry: a live wallpaper's preview, a picture itself.
pub(crate) fn picture(p: &Path) -> PathBuf {
    if !p.is_dir() { return p.into() }
    let preview = object(&p.join("project.json")).and_then(|j| j["preview"].as_str().map(String::from));
    p.join(preview.unwrap_or_else(|| "preview.jpg".into()))
}

/// The wallpaper these settings show when frame-rust runs.
fn shown(s: &Value) -> Option<PathBuf> {
    if s["wallpapers_stopped"] == true { return None }
    s["monitors"].as_object()?.values().find_map(|m| m["wallpaper_path"].as_str()).map(PathBuf::from)
}

/// The live wallpaper playing now.
pub(crate) fn current() -> Option<PathBuf> { if running() { shown(&settings()?) } else { None } }

/// frame-rust holds this mutex for as long as it runs.
fn running() -> bool {
    unsafe {
        let m = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, w!(r"Local\frame-rust-ui-single-instance-v1"));
        m.map(|m| { let _ = CloseHandle(m); }).is_ok()
    }
}

/// End frame-rust; its players go with it. False if it's still there after three seconds.
fn quit() -> bool {
    for _ in 0..30 {
        if !running() { return true }
        let _ = Command::new("taskkill.exe").args(["/F", "/IM", "frame-rust.exe"]).creation_flags(NO_WINDOW).status();
        std::thread::sleep(Duration::from_millis(100));
    }
    !running()
}

/// `\\.\DISPLAY1` and so on, the names frame-rust uses.
fn displays() -> Vec<String> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let mut mi: MONITORINFOEXW = zeroed();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(m, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
            let n = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
            (*(lp.0 as *mut Vec<String>)).push(String::from_utf16_lossy(&mi.szDevice[..n]));
        }
        true.into()
    }
    let mut v: Vec<String> = Vec::new();
    unsafe { let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut v as *mut _ as isize)); }
    v
}

/// Point the settings at `dir` on every display. One player covers them all ("default"), except for
/// programs: each display needs its own copy, and other_monitors is for displays plugged in later.
fn point(s: &mut Value, dir: &Path, program: bool, displays: Vec<String>) {
    let at = json!({ "wallpaper_path": dir.to_string_lossy() });
    s["monitors"] = if program { displays.into_iter().map(|d| (d, at.clone())).collect() } else { json!({ "default": at }) };
    s["other_monitors"] = if program { at } else { Value::Null };
    s["wallpapers_stopped"] = json!(false);
}

/// Show the live wallpaper in `dir`.
pub(crate) fn play(dir: &Path) {
    if settings().is_none() || !quit() { return }
    let Some(mut s) = settings() else { return }; // again: frame-rust may have saved before it ended
    let program = object(&dir.join("project.json")).is_some_and(|j| j["type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case("application")));
    point(&mut s, dir, program, displays());
    let _ = save(&s);
    let _ = Command::new(exe()).arg("--minimized").spawn(); // also when saving failed: back to the old one
}

/// Take a live wallpaper away, so the picture under it shows.
pub(crate) fn stop() {
    if settings().is_none_or(|s| shown(&s).is_none()) || !quit() { return }
    if let Some(mut s) = settings() {
        s["wallpapers_stopped"] = json!(true); // or it'd be back with frame-rust's next start
        let _ = save(&s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_point_at_the_wallpaper() {
        let mut s = json!({ "pause_on_focus": true, "wallpapers_stopped": true, "monitors": { "default": { "wallpaper_path": "old" } } });
        assert_eq!(shown(&s), None);
        point(&mut s, Path::new(r"C:\w"), true, vec![r"\\.\DISPLAY1".into(), r"\\.\DISPLAY6".into()]);
        let at = json!({ "wallpaper_path": r"C:\w" });
        assert_eq!(s, json!({ "pause_on_focus": true, "wallpapers_stopped": false, "monitors": { r"\\.\DISPLAY1": at, r"\\.\DISPLAY6": at }, "other_monitors": at }));
        assert_eq!(shown(&s), Some(r"C:\w".into()));
        point(&mut s, Path::new(r"C:\v"), false, vec![r"\\.\DISPLAY1".into()]);
        assert_eq!((&s["monitors"], &s["other_monitors"]), (&json!({ "default": { "wallpaper_path": r"C:\v" } }), &Value::Null));
        assert_eq!(shown(&json!({})), None);
    }

    #[test]
    fn finds_wallpaper_folders() {
        let root = std::env::temp_dir().join(format!("rbar-live-{}", std::process::id()));
        for d in ["b", "a", ".half", "plain"] { std::fs::create_dir_all(root.join(d)).unwrap() }
        for d in ["b", ".half"] { std::fs::write(root.join(d).join("project.json"), "{}").unwrap() }
        std::fs::write(root.join("a").join("project.json"), "\u{feff}{\"preview\":\"p.png\"}").unwrap();
        assert_eq!(inside(root.clone()), [root.join("a"), root.join("b")]);
        assert_eq!(picture(&root.join("a")), root.join("a").join("p.png"));
        assert_eq!(picture(&root.join("b")), root.join("b").join("preview.jpg"));
        assert_eq!(picture(Path::new(r"C:\x.jpg")), Path::new(r"C:\x.jpg"));
        std::fs::remove_dir_all(root).unwrap();
        assert!(displays().iter().all(|d| d.starts_with(r"\\.\DISPLAY")));
    }
}
