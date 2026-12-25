//! Small `key=value` settings file: settings.txt in `app_dir()` (no secrets here; logins live in store.rs).

use std::path::PathBuf;
use std::sync::Mutex;

/// Cameras play on their own threads: without this, one could read a half-written file.
static LOCK: Mutex<()> = Mutex::new(());

/// Where HikView keeps its files: %APPDATA%\HikView on Windows,
/// ~/Library/Application Support/HikView on macOS, $XDG_CONFIG_HOME/hikview (~/.config/hikview) on Linux.
pub fn app_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return Some(PathBuf::from(std::env::var_os("APPDATA")?).join("HikView"));
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if cfg!(target_os = "macos") {
        return Some(home.join("Library/Application Support/HikView"));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    Some(config.join("hikview"))
}

fn path() -> Option<PathBuf> {
    Some(app_dir()?.join("settings.txt"))
}

fn all() -> Vec<(String, String)> {
    let text = path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn get(key: &str) -> Option<String> {
    let _guard = LOCK.lock();
    all().into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub fn set(key: &str, value: &str) {
    let Some(p) = path() else { return };
    let _guard = LOCK.lock();
    let mut kv: Vec<_> = all().into_iter().filter(|(k, _)| k != key).collect();
    kv.push((key.into(), value.replace(['\r', '\n'], " ")));
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(
        p,
        kv.iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect::<String>(),
    );
}

pub fn flag(key: &str, default: bool) -> bool {
    get(key).map_or(default, |v| v == "1")
}
