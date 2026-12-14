//! Desktop notifications via org.freedesktop.Notifications (Plasma shows
//! them natively). Sent from a helper thread so the UI never waits on D-Bus;
//! each new message replaces the previous one instead of stacking up.
//!
//! The icon goes along as a file of its own: an icon name needs the icon
//! in the theme under that name, which installers do not keep (Shelly 3.4
//! renames it after the AppImage's file), and a path into the AppImage's
//! mount is gone once the app ends, while the notification stays in the
//! history. The desktop entry that starts this AppImage (hint
//! `desktop-entry`) gives Plasma the app's name and icon for the header.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use zbus::blocking::Connection;
use zbus::zvariant::Value;

static LAST_ID: AtomicU32 = AtomicU32::new(0);
static CONN: Mutex<Option<Connection>> = Mutex::new(None);

const ICON_SVG: &[u8] = include_bytes!("../../packaging/icons/io.github.thealhu.pshidbridge.svg");

pub fn send(summary: &str, body: &str) {
    let (summary, body) = (summary.to_string(), body.to_string());
    std::thread::spawn(move || send_now(&summary, &body));
}

/// The app's icon as a file (written once, again if it changed); "" if
/// that fails (the server shows its default icon then).
fn icon_path() -> &'static str {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let path = pshb_core::config::data_dir().join("icon.svg");
        match write_if_changed(&path, ICON_SVG) {
            Ok(()) => path.to_string_lossy().into_owned(),
            Err(e) => {
                pshb_core::logln!("PS HID Bridge: icon for notifications: {}: {e}", path.display());
                String::new()
            }
        }
    })
}

fn write_if_changed(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|old| old == data) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Whole or not at all: a server reading it meanwhile sees the old one.
    let tmp = path.with_extension("svg.tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// The desktop file ID of the entry that starts this app ("" if none).
fn desktop_entry() -> String {
    let running = std::env::var_os("APPIMAGE").map(PathBuf::from);
    pshb_core::install::desktop_entries(running.as_deref())
        .first()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// Show the notification before returning (e.g. right before exiting).
pub fn send_now(summary: &str, body: &str) {
    let mut guard = CONN.lock().unwrap();
    if guard.is_none() {
        *guard = Connection::session().ok();
    }
    let Some(conn) = guard.as_ref() else { return };
    let mut hints: HashMap<&str, Value> = HashMap::from([("transient", Value::from(true))]);
    let entry = desktop_entry();
    if !entry.is_empty() {
        hints.insert("desktop-entry", Value::from(entry));
    }
    let reply = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "PS HID Bridge",
            LAST_ID.load(Ordering::Relaxed),
            icon_path(),
            summary,
            body,
            Vec::<&str>::new(),
            hints,
            3000i32,
        ),
    );
    if let Ok(msg) = reply
        && let Ok(id) = msg.body().deserialize::<u32>()
    {
        LAST_ID.store(id, Ordering::Relaxed);
    }
}
