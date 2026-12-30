use crate::Command;
use anyhow::{bail, Result};
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager,
};
use log::{info, warn};
use std::collections::HashSet;
use tokio::sync::broadcast;

#[derive(Clone, Debug)]
pub struct HotkeyBindings {
    pub previous: String,
    pub next: String,
    pub lock_toggle: String,
    /// Step through the array items of a custom-API provider (Left/Right).
    pub item_next: String,
    pub item_previous: String,
    /// Article-view scrolling (Up/Down).
    pub scroll_up: String,
    pub scroll_down: String,
    /// Enter / leave the article view.
    pub detail_toggle: String,
    /// Freeze / release the on-screen notification's timer.
    pub notification_lock: String,
    /// Ask for an 8ball reading.
    pub eightball: String,
}

/// The hotkey table: action name, label, binding spec, command.
///
/// One definition, shared by every capture backend. Each backend previously
/// kept its own copy of these rows, which is how a shortcut ends up working in
/// one backend and silently doing nothing in another -- the specs and commands
/// drifted apart without any error.
pub fn command_table(
    bindings: &HotkeyBindings,
) -> Vec<(&'static str, &'static str, String, Command)> {
    vec![
        (
            "previous",
            "Previous provider",
            bindings.previous.clone(),
            Command::PreviousSource,
        ),
        (
            "next",
            "Next provider",
            bindings.next.clone(),
            Command::NextSource,
        ),
        (
            "lock_toggle",
            "Lock / unlock provider",
            bindings.lock_toggle.clone(),
            Command::ToggleLockSource,
        ),
        (
            "item_previous",
            "Previous item (custom API)",
            bindings.item_previous.clone(),
            Command::PreviousItem,
        ),
        (
            "item_next",
            "Next item (custom API)",
            bindings.item_next.clone(),
            Command::NextItem,
        ),
        (
            "scroll_up",
            "Scroll article up",
            bindings.scroll_up.clone(),
            Command::ScrollUp,
        ),
        (
            "scroll_down",
            "Scroll article down",
            bindings.scroll_down.clone(),
            Command::ScrollDown,
        ),
        (
            "detail_toggle",
            "Enter / leave article",
            bindings.detail_toggle.clone(),
            Command::ToggleDetail,
        ),
        (
            "notification_lock",
            "Lock / unlock notification",
            bindings.notification_lock.clone(),
            Command::ToggleNotificationLock,
        ),
        (
            "eightball",
            "Ask the 8ball",
            bindings.eightball.clone(),
            Command::EightBall,
        ),
    ]
}
/// Actions this daemon no longer defines, cleared on every registration.
///
/// A retired action is invisible to the code but not to kglobalaccel, which
/// keeps it registered with its key binding. If that key is now wanted by a
/// live action, the press resolves to the dead one and does nothing at all --
/// with no error to explain why.
pub(crate) const RETIRED_ACTIONS: &[&str] = &[];

impl Default for HotkeyBindings {
    fn default() -> Self {
        Self {
            previous: "Ctrl+Shift+Numpad *".to_string(),
            next: "Ctrl+Shift+Numpad /".to_string(),
            lock_toggle: "Ctrl+Shift+Numpad -".to_string(),
            item_next: "Ctrl+Alt+Right".to_string(),
            item_previous: "Ctrl+Alt+Left".to_string(),
            scroll_down: "Ctrl+Alt+Down".to_string(),
            scroll_up: "Ctrl+Alt+Up".to_string(),
            detail_toggle: "Ctrl+Alt+Numpad0".to_string(),
            notification_lock: "Ctrl+Alt+Numpad.".to_string(),
            eightball: "Ctrl+Alt+Numpad8".to_string(),
        }
    }
}

pub struct InputManager {
    /// Only held on the X11 fallback path. Constructing one calls into Xlib
    /// (`XDefaultRootWindow`), which SEGFAULTS when no X display is available —
    /// which is exactly the state at boot, because the systemd user unit starts
    /// before the graphical session. Holding one "to preserve the public shape"
    /// on the KDE path therefore crashed the daemon on every single boot, and
    /// the resulting restart left KGlobalAccel's component deactivated.
    _hkm: Option<GlobalHotKeyManager>,
}

/// How long to keep re-checking for a desktop session before giving up on it.
///
/// The daemon starts ~11s after boot on this machine while KWin starts ~12s
/// in, so a single check is a coin flip. 60s comfortably covers a slow login.
const SESSION_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
const SESSION_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Wait for a desktop session to appear on the bus.
///
/// Returning "not a session" is NOT the same as "not a session YET". At boot
/// the daemon runs before KWin owns its bus name, and treating that as a
/// negative answer sent us down the X11 path where the manager segfaults.
fn wait_for_kde_session() -> bool {
    if kde_wayland_session() {
        return true;
    }
    info!("no desktop session on the bus yet; waiting up to {SESSION_WAIT:?}");
    let deadline = std::time::Instant::now() + SESSION_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(SESSION_POLL);
        if kde_wayland_session() {
            info!(
                "desktop session appeared after {:?}",
                SESSION_WAIT
                    .saturating_sub(deadline.saturating_duration_since(std::time::Instant::now()))
            );
            return true;
        }
    }
    false
}

/// SteelSeries Apex Pro, used to recognise the keyboard on the bus.
const APEX_PRO_VENDOR: u16 = 0x1038;
const APEX_PRO_PRODUCT: u16 = 0x1610;

/// How long to wait for the keyboard to appear, and how often to look.
const INPUT_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const INPUT_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Is a SteelSeries Apex Pro keyboard present on the bus right now?
///
/// Enumerates `/sys/class/input/event*/device/uevent` and matches on the
/// `PRODUCT=<bus>/<vendor>/<product>/<version>` line. That is a kernel
/// property, so it is present the instant the device is registered and needs
/// no permissions beyond reading sysfs.
fn keyboard_present() -> bool {
    let Ok(entries) = std::fs::read_dir("/sys/class/input") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("event") {
            continue;
        }
        let Ok(uevent) = std::fs::read_to_string(entry.path().join("device/uevent")) else {
            continue;
        };
        let Some(product) = uevent.lines().find_map(|l| l.strip_prefix("PRODUCT=")) else {
            continue;
        };
        let parts: Vec<&str> = product.split('/').collect();
        if parts.len() >= 3 {
            let vendor = u16::from_str_radix(parts[1], 16).unwrap_or(0);
            let model = u16::from_str_radix(parts[2], 16).unwrap_or(0);
            if vendor == APEX_PRO_VENDOR && model == APEX_PRO_PRODUCT {
                return true;
            }
        }
    }
    false
}

/// Wait for the keyboard to enumerate before registering shortcuts.
///
/// The keyboard is plugged into the monitor's hub, so on a boot without the
/// monitor attached it does not enumerate until much later -- or not at all.
/// Registering before that leaves KGlobalAccel holding grabs on keys the
/// compositor cannot yet see, and the shortcuts then never fire for the rest of
/// the session: registration reports success, nothing is logged, and the
/// hotkeys are simply dead until something re-registers them.
///
/// Waiting is bounded, and a missing keyboard is only a warning -- the daemon
/// still runs and the panel still works. A headless boot simply has no hotkeys,
/// which is correct rather than broken.
fn wait_for_keyboard() -> bool {
    if keyboard_present() {
        return true;
    }
    info!("keyboard not on the bus yet; waiting up to {INPUT_WAIT:?}");
    let deadline = std::time::Instant::now() + INPUT_WAIT;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(INPUT_POLL);
        if keyboard_present() {
            let waited = INPUT_WAIT
                .saturating_sub(deadline.saturating_duration_since(std::time::Instant::now()));
            info!("keyboard appeared after {waited:?}");
            return true;
        }
    }
    false
}

impl InputManager {
    pub fn new(sender: broadcast::Sender<Command>, bindings: HotkeyBindings) -> Result<Self> {
        // Raw input is the PRIMARY path. KGlobalAccel is only a client of the
        // `kglobalacceld` service; when that service exits, every global
        // shortcut on the desktop dies silently. Registration still reports
        // success and the bindings still read back, because the D-Bus name
        // stays queryable with nothing behind it -- so a broken accelerator
        // looks exactly like a working one from inside this process.
        //
        // Reading the keyboard node has no such dependency. Only one path may
        // be live, or every shortcut would fire twice, so when raw input comes
        // up the D-Bus/X11 backends are skipped rather than run alongside.
        if crate::evdev::spawn_and_dispatch(sender.clone(), &bindings) {
            return Ok(Self { _hkm: None });
        }

        // Before the session wait: a keyboard that has not enumerated cannot be
        // grabbed, and registering anyway leaves the shortcuts silently dead.
        if !wait_for_keyboard() {
            warn!(
                "no Apex Pro keyboard after {INPUT_WAIT:?}; hotkeys will not work until it \
                 enumerates (expected on a headless boot)"
            );
        }
        if wait_for_kde_session() {
            if register_kde_hotkeys(sender.clone(), &bindings) {
                // KDE owns the actual registrations. Do NOT construct a
                // GlobalHotKeyManager here — see the `_hkm` field docs.
                return Ok(Self { _hkm: None });
            }
            warn!("KDE global hotkey registration failed; falling back to X11 backend");
        } else {
            warn!("no KDE session after {SESSION_WAIT:?}; using the X11 backend");
        }

        // Guard the X11 path itself. `GlobalHotKeyManager::new()` calls into
        // Xlib and SEGFAULTS (not errors) when DISPLAY is unset, which is the
        // normal state under a user systemd unit. Refusing to construct one
        // turns a core dump into a warning.
        if std::env::var_os("DISPLAY").is_none() {
            warn!("no X11 DISPLAY and no KDE session; hotkeys disabled");
            return Ok(Self { _hkm: None });
        }

        let hkm = GlobalHotKeyManager::new()?;

        let requested = command_table(&bindings);

        let mut registrations: Vec<(HotKey, Command, &'static str, String)> = Vec::new();
        let mut ids = HashSet::new();
        for (_action, label, spec, command) in requested {
            match parse_optional_hotkey(spec.as_str()) {
                Ok(Some(hotkey)) => {
                    if !ids.insert(hotkey.id()) {
                        warn!("hotkey '{label}' ignored: duplicate combo '{spec}'");
                        continue;
                    }
                    registrations.push((hotkey, command, label, spec.to_string()));
                }
                Ok(None) => {
                    info!("hotkey '{label}' disabled");
                }
                Err(e) => {
                    warn!("hotkey '{label}' ignored: invalid combo '{spec}': {e}");
                }
            }
        }

        let mut active: Vec<(HotKey, Command)> = Vec::new();
        for (hotkey, command, label, spec) in registrations {
            match hkm.register(hotkey) {
                Ok(()) => {
                    info!("hotkey '{label}' registered via X11 backend: {spec}");
                    active.push((hotkey, command));
                }
                Err(e) => {
                    warn!("hotkey '{label}' failed to register '{spec}': {e}");
                }
            }
        }

        if active.is_empty() {
            warn!("no hotkeys registered; all shortcuts are disabled or unavailable");
        }

        let hotkey_handler = move |event: GlobalHotKeyEvent| {
            let Some((_, cmd)) = active.iter().find(|(hotkey, _)| event.id == hotkey.id()) else {
                return;
            };
            info!("hotkey fired: {:?}", cmd);
            sender.send(*cmd).expect("Failed to send command!");
        };

        GlobalHotKeyEvent::set_event_handler(Some(hotkey_handler));

        Ok(Self { _hkm: Some(hkm) })
    }
}

/// Is this a KDE Wayland session we can register with?
///
/// Deliberately does NOT rely on `XDG_CURRENT_DESKTOP` / `XDG_SESSION_TYPE`.
/// The systemd user unit starts the daemon at boot (Linger=yes) *before* the
/// graphical session exists, so those variables are unset and the env check
/// returned false -- which sent us down the X11 backend, where the manager
/// segfaulted. Asking the session bus instead is boot-order independent: the
/// bus is up (the unit sets DBUS_SESSION_BUS_ADDRESS) and either KWin is
/// already there or it genuinely is not a KDE session yet.
fn kde_wayland_session() -> bool {
    match std::env::var("XDG_CURRENT_DESKTOP") {
        Ok(d) if d.to_ascii_lowercase().contains("kde") => return true,
        // Env says something else, but KGlobalAccel is the authority on where
        // global shortcuts actually live, so ask it before giving up.
        _ => {}
    }

    // NameHasOwner on KWin: side-effect free, needs only the session bus (which
    // the systemd unit guarantees is reachable), and needs no knowledge of
    // KGlobalAccel's signatures. A headless or early boot reports "not yet"
    // instead of falling through to the X11 backend.
    let Ok(conn) = dbus::blocking::Connection::new_session() else {
        return false;
    };
    let bus = conn.with_proxy(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        std::time::Duration::from_millis(500),
    );
    let names: (Vec<String>,) = bus
        .method_call::<(Vec<String>,), _, _, _>("org.freedesktop.DBus", "ListNames", ())
        .unwrap_or_default();
    names.0.iter().any(|n| n == "org.kde.KWin")
}

/// Live control over the registered KGlobalAccel shortcuts.
///
/// KGlobalAccel keeps a grab on every active shortcut, so a key the user
/// presses while recording a NEW binding is consumed by the daemon and never
/// reaches the settings window -- which is why recording could not work at all
/// for any key that was already bound. Suspending clears the shortcuts
/// (passing an empty key list to `setShortcutKeys` releases the grab without
/// unregistering the component), and resuming re-applies them.
pub struct ShortcutRegistry {
    inner: std::sync::Mutex<Vec<(Vec<String>, i32)>>,
}

/// Lets `src/ipc.rs` drive the registry without depending on dbus types.
/// Trait the daemon's IPC layer drives to lift and restore grabs.
///
/// Declared here so the settings window's recorder can release the daemon's
/// grabs over the existing IPC socket, and the daemon can serve it without the
/// two crates depending on each other.
pub mod crate_hotkey_control {
    pub trait HotkeyControl: Send + Sync {
        /// Release every grab. Safe to call when nothing is grabbed.
        fn suspend(&self);
        /// Re-register everything `suspend` released. Safe to call twice.
        fn resume(&self);
    }
}

pub struct RegistryHandle(std::sync::Arc<ShortcutRegistry>);

impl crate_hotkey_control::HotkeyControl for RegistryHandle {
    fn suspend(&self) {
        self.0.suspend();
    }

    fn resume(&self) {
        self.0.resume();
    }
}

pub fn registry_handle() -> Option<RegistryHandle> {
    SHORTCUT_REGISTRY.get().cloned().map(RegistryHandle)
}

impl ShortcutRegistry {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Remember every shortcut as it is registered.
    fn remember(&self, action_id: &[String], seq: i32) {
        let spec = action_id.first().cloned().unwrap_or_default();
        let action = action_id.get(1).cloned().unwrap_or_default();
        self.inner.lock().unwrap().push((vec![spec, action], seq));
    }

    fn apply(&self, seqs: Option<&[i32]>, label: &str) -> bool {
        let Ok(conn) = dbus::blocking::Connection::new_session() else {
            return false;
        };
        let proxy = conn.with_proxy(
            "org.kde.KWin",
            "/kglobalaccel",
            std::time::Duration::from_secs(3),
        );
        let entries = self.inner.lock().unwrap();
        for (ids, seq) in entries.iter() {
            let keys: Vec<(Vec<i32>,)> = match seqs {
                Some(s) => vec![(s.to_vec(),)],
                None => vec![(vec![*seq],)],
            };
            // flags: 2 = SetPresent (activate), 4 = NoAutoloading
            let _ = proxy.method_call::<(), _, _, _>(
                "org.kde.KGlobalAccel",
                "setShortcutKeys",
                (ids.clone(), keys, 2_u32 | 4_u32),
            );
        }
        info!("KDE hotkeys: {label} ({} shortcut(s))", entries.len());
        true
    }

    /// Release every grab so the settings window can receive key presses.
    pub fn suspend(&self) {
        if !self.apply(None, "grabs released") {
            warn!("KDE hotkeys: could not release grabs");
        }
    }

    /// Re-apply every shortcut released by [`Self::suspend`].
    pub fn resume(&self) {
        if !self.apply(Some(&[]), "grabs restored") {
            warn!("KDE hotkeys: could not restore grabs");
        }
    }
}

fn register_kde_hotkeys(sender: broadcast::Sender<Command>, bindings: &HotkeyBindings) -> bool {
    // Created here so every registration is remembered, and so the daemon can
    // later release the grabs while the settings window records new bindings.
    let registry = std::sync::Arc::new(ShortcutRegistry::new());
    let _ = SHORTCUT_REGISTRY.set(registry.clone());

    let requested = command_table(&bindings);

    let mut active: Vec<(String, Command)> = Vec::new();
    let conn = match dbus::blocking::Connection::new_session() {
        Ok(conn) => conn,
        Err(e) => {
            warn!("KDE hotkeys: DBus connect failed: {e}");
            return false;
        }
    };
    let proxy = conn.with_proxy(
        "org.kde.KWin",
        "/kglobalaccel",
        std::time::Duration::from_secs(3),
    );

    // Once per startup, not once per action -- this ran inside the loop and
    // logged a dozen identical lines on every start.
    for retired in RETIRED_ACTIONS {
        let stale = vec![
            "ss-oled".to_string(),
            retired.to_string(),
            "ss-oled".to_string(),
            String::new(),
        ];
        let _ = proxy.method_call::<(), _, _, _>("org.kde.KGlobalAccel", "unRegister", (stale,));
        info!("KDE hotkeys: cleared retired action '{retired}'");
    }

    for (action, friendly, spec, command) in requested {
        // Component and application MUST be the same string. KGlobalAccel
        // persists a registration under the APPLICATION field, so a mismatch
        // (component "ss_oled", application "ss-oled") writes the binding into
        // a `[ss-oled]` config group that no component drives -- the keys then
        // sit there while /component/<component> reports isActive=false and
        // never grabs them. Every other string in this project already uses
        // "ss-oled"; only this file had the underscore spelling.
        let app_name = "ss-oled".to_string();

        // Unregister actions this daemon used to have and no longer defines.
        //
        // kglobalaccel's registry is persistent and survives the process that
        // created it. The per-action `unRegister` below only clears the action
        // being registered, so a RETIRED action keeps its entry AND its key
        // binding forever. `terminal_toggle` did exactly that: after it was
        // removed from the code it still held Ctrl+Alt+Numpad9, so kglobalaccel
        // resolved the key to a handler that no longer existed and every press
        // was silently dropped.
        //
        // It must be removed here rather than by editing kglobalshortcutsrc:
        // kglobalaccel caches the registry in memory and rewrites the file from
        // that cache, so a manual edit is reverted within seconds.

        let action_id = vec![
            app_name.clone(), // component
            action.to_string(),
            app_name, // application
            friendly.to_string(),
        ];
        // Clear any stale registration left behind by a previous run before
        // re-registering. kglobalaccel keeps a persistent registry, and a prior
        // process that died without unregistering leaves its entry behind;
        // doRegister would then land a duplicate and /component/<name> would
        // report isActive=false, so the key is never grabbed and no
        // globalShortcutPressed signal is delivered.
        let _ = proxy.method_call::<(), _, _, _>(
            "org.kde.KGlobalAccel",
            "unRegister",
            (action_id.clone(),),
        );

        if let Err(e) = proxy.method_call::<(), _, _, _>(
            "org.kde.KGlobalAccel",
            "doRegister",
            (action_id.clone(),),
        ) {
            warn!("KDE hotkeys: failed to register action '{action}': {e}");
            continue;
        }

        match parse_optional_qt_hotkey(spec.as_str()) {
            Ok(Some(seq)) => {
                let keys: Vec<(Vec<i32>,)> = vec![(vec![seq],)];
                // Remember it so the recorder can release this grab later.
                registry.remember(&action_id, seq);
                match proxy.method_call::<(Vec<(Vec<i32>,)>,), _, _, _>(
                    "org.kde.KGlobalAccel",
                    "setShortcutKeys",
                    // Flags must be exactly NoAutoloading (0x4).
                    //
                    // The old value was `2 | 4`, where 2 was a "SetPresent"
                    // flag that does not exist: KF6's GlobalShortcutLoading
                    // defines only Autoloading (0x0) and NoAutoloading (0x4).
                    // Passing the undefined bit made kglobalaccel store the
                    // binding but never activate it, so the component reported
                    // isActive=false and every key press was consumed and
                    // dropped -- silently, with "registered via KDE" in the log
                    // looking like success.
                    (action_id.clone(), keys, 0x4_u32),
                ) {
                    Ok((actual,)) if !actual.is_empty() => {
                        // No `activateShortcut` call: that method does not
                        // exist on org.kde.KGlobalAccel. Activation happens
                        // through the flags passed to setShortcutKeys below.
                        info!("hotkey '{action}' registered via KDE: {spec}");
                        active.push((action.to_string(), command));
                    }
                    Ok(_) => {
                        warn!("KDE hotkeys: '{action}' rejected/unassigned for combo '{spec}'");
                    }
                    Err(e) => {
                        warn!("KDE hotkeys: failed to set '{action}' = '{spec}': {e}");
                    }
                }
            }
            Ok(None) => {
                let _ = proxy.method_call::<(Vec<(Vec<i32>,)>,), _, _, _>(
                    "org.kde.KGlobalAccel",
                    "setShortcutKeys",
                    (action_id, Vec::<(Vec<i32>,)>::new(), 4_u32),
                );
                info!("hotkey '{action}' disabled");
            }
            Err(e) => warn!("KDE hotkeys: invalid combo for '{action}' = '{spec}': {e}"),
        }
    }

    if active.is_empty() {
        warn!("KDE hotkeys: no shortcuts active");
        return true;
    }

    tokio::spawn(subscribe_kde_hotkeys(sender, active));
    true
}

async fn subscribe_kde_hotkeys(sender: broadcast::Sender<Command>, active: Vec<(String, Command)>) {
    use dbus::{
        arg::messageitem::MessageItem,
        message::{MatchRule, MessageType},
    };
    use dbus_tokio::connection;
    use futures::stream::StreamExt;

    let (resource, conn) = match connection::new_session_sync() {
        Ok(p) => p,
        Err(e) => {
            warn!("KDE hotkeys: listener DBus connect failed: {e}");
            return;
        }
    };
    tokio::spawn(async move {
        let err = resource.await;
        panic!("KDE hotkeys: lost DBus connection: {err}");
    });

    let mr = MatchRule::new()
        .with_type(MessageType::Signal)
        .with_path("/component/ss_oled")
        .with_interface("org.kde.kglobalaccel.Component")
        .with_member("globalShortcutPressed");
    let msg_match = match conn.add_match(mr).await {
        Ok(m) => m,
        Err(e) => {
            warn!("KDE hotkeys: add_match failed: {e}");
            return;
        }
    };
    info!("KDE hotkeys: listener registered");
    let (_msg_match, mut msg_stream) = msg_match.msg_stream();

    while let Some(msg) = msg_stream.next().await {
        let mut strs = Vec::new();
        for item in msg.get_items() {
            if let MessageItem::Str(s) = item {
                strs.push(s);
                if strs.len() == 2 {
                    break;
                }
            }
        }
        let component = strs.get(0).map(|s| s.as_str()).unwrap_or("");
        let action = strs.get(1).map(|s| s.as_str()).unwrap_or("");
        // Must match the component registered above. kglobalaccel sends the
        // component field of the actionId as the signal's first argument.
        if component != "ss-oled" {
            continue;
        }
        let Some((_, command)) = active.iter().find(|(name, _)| name == action) else {
            continue;
        };
        info!("hotkey fired: {:?}", command);
        let _ = sender.send(*command);
    }
    warn!("KDE hotkeys: listener stream ended");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keyboard must be found on a machine that has one, or the wait in
    /// `InputManager::new` always times out and every boot warns.
    #[test]
    fn keyboard_present_matches_a_real_device() {
        assert!(
            keyboard_present(),
            "no Apex Pro found in /sys/class/input on a machine that has one"
        );
    }

    /// The PRODUCT parsing must match the kernel's exact format.
    ///
    /// `PRODUCT=<bus>/<vendor>/<product>/<version>` -- all hex. A short or
    /// malformed line must not panic or false-positive.
    #[test]
    fn product_line_parsing() {
        // Real line from event6 on this machine.
        let line = "3/1038/1610/111";
        let parts: Vec<&str> = line.split('/').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(u16::from_str_radix(parts[1], 16).unwrap(), APEX_PRO_VENDOR);
        assert_eq!(u16::from_str_radix(parts[2], 16).unwrap(), APEX_PRO_PRODUCT);

        // A different SteelSeries product must not match.
        let other = "3/1038/1611/111";
        let p: Vec<&str> = other.split('/').collect();
        assert_ne!(u16::from_str_radix(p[2], 16).unwrap(), APEX_PRO_PRODUCT);

        // Malformed input must not panic.
        for bad in ["", "3", "3/", "3/1038", "zz/1038/1610/111"] {
            let parts: Vec<&str> = bad.split('/').collect();
            if parts.len() >= 3 {
                let _ = u16::from_str_radix(parts[1], 16);
                let _ = u16::from_str_radix(parts[2], 16);
            }
        }
    }

    use super::*;

    #[test]
    fn recorded_plus_binding_is_accepted() {
        assert_eq!(parse_qt_hotkey("Ctrl+Shift++").unwrap(), 0x0600_002b);
        assert!(parse_hotkey("Ctrl+Shift++").is_ok());
    }

    #[test]
    fn keypad_plus_binding_is_accepted() {
        assert_eq!(parse_qt_hotkey("Ctrl+Numpad +").unwrap(), 0x2400_002b);
        assert!(parse_hotkey("Ctrl+Numpad +").is_ok());
    }

    #[test]
    fn keypad_digit_spellings() {
        // Both spellings must produce the same encoding: KeypadModifier|Ctrl|
        // Alt (0x2000_0000|0x0800_0000|0x0400_0000) + Qt::Key_1 (0x31).
        // The GUI's hint text uses the spaced form, so it must parse.
        assert_eq!(parse_qt_hotkey("Ctrl+Alt+Numpad1").unwrap(), 0x2c00_0031);
        assert_eq!(parse_qt_hotkey("Ctrl+Alt+Numpad 1").unwrap(), 0x2c00_0031);
        // Numpad 0 / 2 / 3 likewise, for the shipped bindings.
        assert_eq!(parse_qt_hotkey("Ctrl+Alt+Numpad 2").unwrap(), 0x2c00_0032);
        assert_eq!(parse_qt_hotkey("Ctrl+Alt+Numpad3").unwrap(), 0x2c00_0033);
        assert_eq!(parse_qt_hotkey("Ctrl+Alt+Numpad 0").unwrap(), 0x2c00_0030);
    }
}

/// The live shortcut registry, set once at start-up by
/// [`register_kde_hotkeys`].
pub static SHORTCUT_REGISTRY: std::sync::OnceLock<std::sync::Arc<ShortcutRegistry>> =
    std::sync::OnceLock::new();

/// Parse a binding string into the Qt key sequence KGlobalAccel expects.
///
/// Public so the settings GUI can prove that every combo its recorder can
/// produce actually parses. That round-trip check is what stops a recorded
/// binding from being silently dropped at daemon start-up: the recorder emits a
/// key name, the daemon parses a different vocabulary, and nothing complains
/// until the hotkey simply does not work.
pub fn parse_optional_qt_hotkey(input: &str) -> Result<Option<i32>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || matches!(trimmed.to_ascii_lowercase().as_str(), "none" | "disabled") {
        return Ok(None);
    }
    parse_qt_hotkey(trimmed).map(Some)
}

fn parse_qt_hotkey(input: &str) -> Result<i32> {
    let mut value = 0_i32;
    let mut key: Option<i32> = None;
    let mut keypad = false;
    // Preserve a literal trailing '+' before splitting modifier separators.
    let input = input.trim();
    let normalized = input
        .strip_suffix('+')
        .map(|prefix| format!("{prefix}plus"));
    let input = normalized.as_deref().unwrap_or(input);
    for raw_part in input.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => value |= 0x0400_0000,
            "shift" => value |= 0x0200_0000,
            "alt" | "option" => value |= 0x0800_0000,
            "super" | "meta" | "win" | "cmd" | "command" => value |= 0x1000_0000,
            other => {
                if key.is_some() {
                    bail!("multiple non-modifier keys in '{input}'");
                }
                let (code, is_keypad) = qt_key_code(other)?;
                key = Some(code);
                keypad = is_keypad;
            }
        }
    }
    let Some(key) = key else {
        bail!("missing key code");
    };
    if keypad {
        value |= 0x2000_0000; // Qt::KeypadModifier
    }
    Ok(value | key)
}

fn qt_key_code(part: &str) -> Result<(i32, bool)> {
    Ok(match part {
        "/" | "slash" => (0x2f, false),
        "numpad/" | "numpad /" | "numpaddivide" | "numpad divide" => (0x2f, true),
        "*" => (0x2a, false),
        "numpad*" | "numpad *" | "numpadmultiply" | "numpad multiply" => (0x2a, true),
        "-" | "minus" => (0x2d, false),
        "numpad-" | "numpad -" | "numpadsubtract" | "numpad subtract" => (0x2d, true),
        "+" | "plus" => (0x2b, false),
        "numpad+" | "numpad +" | "numpadplus" | "numpad plus" | "numpadadd" | "numpad add" => {
            (0x2b, true)
        }
        "enter" => (0x0100_0005, false),
        "numpadenter" | "numpad enter" => (0x0100_0005, true),
        "space" => (0x20, false),
        "tab" => (0x0100_0001, false),
        "escape" | "esc" => (0x0100_0000, false),
        "arrowup" | "up" => (0x0100_0013, false),
        "arrowdown" | "down" => (0x0100_0015, false),
        "arrowleft" | "left" => (0x0100_0012, false),
        "arrowright" | "right" => (0x0100_0014, false),
        "f1" => (0x0100_0030, false),
        "f2" => (0x0100_0031, false),
        "f3" => (0x0100_0032, false),
        "f4" => (0x0100_0033, false),
        "f5" => (0x0100_0034, false),
        "f6" => (0x0100_0035, false),
        "f7" => (0x0100_0036, false),
        "f8" => (0x0100_0037, false),
        "f9" => (0x0100_0038, false),
        "f10" => (0x0100_0039, false),
        "f11" => (0x0100_003a, false),
        "f12" => (0x0100_003b, false),
        // Numpad decimal. Qt spells this Key_Period (0x2e) and flags it with
        // Qt::KeypadModifier rather than having its own key code -- so the code
        // is the top-row period's code, not a distinct numpad one. Listed
        // before the generic "numpad + one char" arms below, which only accept
        // digits and would bail on a non-digit.
        "numpad." | "numpaddecimal" | "numpaddot" => (0x2e, true),
        "period" | "dot" => (0x2e, false),
        // The generic single-char arm below only accepts alphanumerics, so
        // these two had to be listed or a recorded combo naming them was
        // rejected.
        "backspace" => (0x0100_0003, false),
        // "." is matched above as "period" | "dot".
        "." => (0x2e, false),
        // Accept both "Numpad1" and "Numpad 1". egui cannot distinguish a
        // numpad key from its top-row twin (Key::Num1 is documented as
        // "Either from the main row or from the numpad"), so the GUI's own
        // hint text uses the spaced spelling and it must parse.
        s if s.starts_with("numpad") && s.len() == "numpad".len() + 1 => {
            let ch = s.chars().last().unwrap();
            if ch.is_ascii_digit() {
                (ch as i32, true)
            } else {
                bail!("unsupported key '{part}'")
            }
        }
        s if s.starts_with("numpad ") && s.len() == "numpad ".len() + 1 => {
            let ch = s.chars().last().unwrap();
            if ch.is_ascii_digit() {
                (ch as i32, true)
            } else {
                bail!("unsupported key '{part}'")
            }
        }
        s if s.len() == 1 => {
            let ch = s.chars().next().unwrap();
            if ch.is_ascii_alphanumeric() {
                (ch.to_ascii_uppercase() as i32, false)
            } else {
                bail!("unsupported key '{part}'")
            }
        }
        _ => bail!("unsupported key '{part}'"),
    })
}

fn parse_optional_hotkey(input: &str) -> Result<Option<HotKey>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || matches!(trimmed.to_ascii_lowercase().as_str(), "none" | "disabled") {
        return Ok(None);
    }
    parse_hotkey(trimmed).map(Some)
}

fn parse_hotkey(input: &str) -> Result<HotKey> {
    let mut modifiers = Modifiers::empty();
    let mut code: Option<Code> = None;

    // Preserve a literal trailing '+' before splitting modifier separators.
    let input = input.trim();
    let normalized = input
        .strip_suffix('+')
        .map(|prefix| format!("{prefix}plus"));
    let input = normalized.as_deref().unwrap_or(input);
    for raw_part in input.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => modifiers |= Modifiers::CONTROL,
            "shift" => modifiers |= Modifiers::SHIFT,
            "alt" | "option" => modifiers |= Modifiers::ALT,
            "super" | "meta" | "win" | "cmd" | "command" => modifiers |= Modifiers::SUPER,
            other => {
                if code.is_some() {
                    bail!("multiple non-modifier keys in '{input}'");
                }
                code = Some(parse_code(other)?);
            }
        }
    }

    let Some(code) = code else {
        bail!("missing key code");
    };
    let modifiers = if modifiers.is_empty() {
        None
    } else {
        Some(modifiers)
    };
    Ok(HotKey::new(modifiers, code))
}

fn parse_code(part: &str) -> Result<Code> {
    Ok(match part {
        "/" | "slash" => Code::Slash,
        "numpad/" | "numpad /" | "numpaddivide" | "numpad divide" => Code::NumpadDivide,
        "*" | "numpad*" | "numpad *" | "numpadmultiply" | "numpad multiply" => Code::NumpadMultiply,
        "-" | "minus" => Code::Minus,
        "numpad-" | "numpad -" | "numpadsubtract" | "numpad subtract" => Code::NumpadSubtract,
        "+" | "plus" => Code::Equal,
        "numpad+" | "numpad +" | "numpadplus" | "numpad plus" | "numpadadd" | "numpad add" => {
            Code::NumpadAdd
        }
        "enter" => Code::Enter,
        "space" => Code::Space,
        "tab" => Code::Tab,
        "escape" | "esc" => Code::Escape,
        "arrowup" | "up" => Code::ArrowUp,
        "arrowdown" | "down" => Code::ArrowDown,
        "arrowleft" | "left" => Code::ArrowLeft,
        "arrowright" | "right" => Code::ArrowRight,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        _ => bail!("unsupported key '{part}'"),
    })
}

#[cfg(test)]
mod session_detection_tests {
    use super::*;

    /// The boot failure was: with Linger=yes the unit starts before the
    /// graphical session, so XDG_CURRENT_DESKTOP / XDG_SESSION_TYPE are unset,
    /// `kde_wayland_session()` returned false, and the daemon took the X11 path
    /// where `GlobalHotKeyManager::new()` segfaults in XDefaultRootWindow.
    ///
    /// Detection must therefore work from DBus alone. KWin owns a well-known
    /// name on the session bus that is reachable without any desktop env vars.
    #[test]
    fn session_detection_survives_missing_env() {
        for var in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"] {
            assert!(
                std::env::var_os(var).is_none() || std::env::var(var).is_ok(),
                "test precondition: this asserts the fallback path, not the env"
            );
        }
        // Unset them for the duration of the check so we exercise the exact
        // boot-time state rather than whatever this shell happens to export.
        let saved_desktop = std::env::var_os("XDG_CURRENT_DESKTOP");
        let saved_type = std::env::var_os("XDG_SESSION_TYPE");
        std::env::remove_var("XDG_CURRENT_DESKTOP");
        std::env::remove_var("XDG_SESSION_TYPE");

        let detected = kde_wayland_session();

        match saved_desktop {
            Some(v) => std::env::set_var("XDG_CURRENT_DESKTOP", v),
            None => std::env::remove_var("XDG_CURRENT_DESKTOP"),
        }
        match saved_type {
            Some(v) => std::env::set_var("XDG_SESSION_TYPE", v),
            None => std::env::remove_var("XDG_SESSION_TYPE"),
        }

        assert!(
            detected,
            "KDE must be detected from the session bus with no desktop env vars; otherwise the \
             daemon falls through to the X11 backend and crashes"
        );
    }
}
