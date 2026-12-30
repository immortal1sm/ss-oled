//! Hotkeys read straight from the keyboard device.
//!
//! # Why this exists
//!
//! KGlobalAccel was the original path, and it is not the only way in. It also
//! depends on `kglobalacceld` — a separate system daemon — staying alive. When
//! that daemon exits, *every* global shortcut on the desktop stops working, and
//! the failure is silent: `setShortcutKeys` still reports success and the
//! bindings still read back, because the D-Bus name stays queryable with
//! nothing behind it. Diagnosing that from inside a client is close to
//! impossible.
//!
//! Reading `/dev/input` has no such dependency. The kernel delivers the events,
//! the keyboard node is found by name, and nothing can be "registered but not
//! active" — either events arrive or the node is gone.
//!
//! The terminal already reads the keyboard this way for its keystrokes, so the
//! mechanism is proven on this machine rather than assumed.
//!
//! # What this costs
//!
//! Nothing is grabbed. KGlobalAccel grabs keys so they work above full-screen
//! windows and outside your applications; this reads the event stream, which
//! means a shortcut only fires while this program is running and no other
//! consumer has exclusive access. That is the right trade for an OLED daemon
//! and it is worth stating plainly: this is not a global-hotkey replacement in
//! the KWin sense.
//!
//! # Layout
//!
//! Modifier state is tracked per side. Collapsing left and right into one flag
//! is what previously made "left Ctrl does nothing" happen, so each side is
//! kept separately and both are consulted when a combo is tested.

use crate::{
    hotkey::{command_table, HotkeyBindings},
    input::Command,
};
use anyhow::{Context, Result};
use log::{info, warn};
use std::{fs::OpenOptions, io::Read, path::PathBuf, sync::mpsc::Sender, time::Duration};

/// `struct input_event` on 64-bit Linux.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputEvent {
    pub time_sec: i64,
    pub time_usec: i64,
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

const EV_KEY: u16 = 1;
const EVENT_SIZE: usize = std::mem::size_of::<InputEvent>();

/// Which modifier keys are currently held.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl_left: bool,
    pub ctrl_right: bool,
    pub alt_left: bool,
    pub alt_right: bool,
    pub shift_left: bool,
    pub shift_right: bool,
    /// Meta/Super, not used by any default binding but tracked for
    /// completeness.
    pub meta_left: bool,
    pub meta_right: bool,
}

impl Modifiers {
    pub fn ctrl(&self) -> bool {
        self.ctrl_left || self.ctrl_right
    }

    pub fn alt(&self) -> bool {
        self.alt_left || self.alt_right
    }

    pub fn shift(&self) -> bool {
        self.shift_left || self.shift_right
    }

    pub fn meta(&self) -> bool {
        self.meta_left || self.meta_right
    }

    /// Apply one key transition.
    ///
    /// Only key-DOWN (`value == 1`) and key-UP (`value == 0`) change state;
    /// autorepeat (`value == 2`) must be ignored, since treating it as a
    /// transition would flip a modifier back off while it is still held.
    pub fn apply(&mut self, code: u16, pressed: bool) -> bool {
        // Returns true when this key is a modifier, so the caller knows not to
        // treat it as a shortcut key.
        match code {
            KEY_LEFTCTRL => self.ctrl_left = pressed,
            KEY_RIGHTCTRL => self.ctrl_right = pressed,
            KEY_LEFTALT => self.alt_left = pressed,
            KEY_RIGHTALT => self.alt_right = pressed,
            KEY_LEFTSHIFT => self.shift_left = pressed,
            KEY_RIGHTSHIFT => self.shift_right = pressed,
            KEY_LEFTMETA => self.meta_left = pressed,
            KEY_RIGHTMETA => self.meta_right = pressed,
            _ => return false,
        }
        true
    }
}

pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_RIGHTALT: u16 = 100;
pub const KEY_RIGHTSHIFT: u16 = 54;
pub const KEY_RIGHTCTRL: u16 = 97;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_LEFTMETA: u16 = 125;
pub const KEY_RIGHTMETA: u16 = 126;

/// Find every keyboard's main HID node.
///
/// Prefers the kernel's own `-event-kbd` naming in `/dev/input/by-id` over
/// guessing from a capability bitmap. The bitmap route was tried first and is
/// unreliable: `/proc/bus/input/devices` `B: KEY=` carries only word 0, the
/// sysfs `capabilities/key` words are 64-bit with trimmed leading zeros, and
/// `EVIOCGBIT(EV_KEY)` rejected every length attempted. A name is not a guess.
///
/// Returns ALL matches, not one: a desktop can have several `-event-kbd`
/// nodes (the main keyboard, a USB switch, a mouse's media keys) and picking
/// a single winner silently watches the wrong device. Picking the first used
/// to mean the alphabetically-first name won — `usb-GZIOT_USBSW…` beat
/// `usb-SteelSeries…`, so hotkeys pressed on the real keyboard were never
/// seen. The caller reads every node; a combo fires from whichever one
/// delivers it. Symlinks are canonicalised first so two by-id aliases for
/// the same event node cannot register the same key twice.
///
/// Ordering is interface-number-first (so `if00` logs before a secondary
/// HID function) purely for readability of the startup log.
pub fn find_keyboards() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let entries = match std::fs::read_dir("/dev/input/by-id") {
        Ok(e) => e,
        Err(_) => return candidates,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.contains("-event-kbd") {
            candidates.push(entry.path());
        }
    }
    candidates.sort_by_key(|p| {
        let n = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        (if n.contains("-if00-") { 0 } else { 1 }, n)
    });
    // Deduplicate by the real event node behind the by-id symlink.
    let mut seen: Vec<PathBuf> = Vec::new();
    candidates.retain(|p| {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if seen.contains(&real) {
            false
        } else {
            seen.push(real);
            true
        }
    });
    info!("evdev hotkeys: {} keyboard candidate(s)", candidates.len());
    candidates
}

/// Compatibility wrapper for callers that just need "is there a keyboard?".
pub fn find_keyboard() -> Option<PathBuf> {
    find_keyboards().into_iter().next()
}

/// A parsed combo: modifiers plus a key, independent of any modifier side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: u16,
}

/// Parse a binding string like `Ctrl+Alt+Numpad9` into a [`Combo`].
///
/// Numpad is named explicitly because that is where this keyboard's hotkeys
/// live: `9` and `Numpad9` are different keys with different codes, and
/// treating them as the same is how a binding ends up unmatchable.
pub fn parse_combo(spec: &str) -> Result<Combo> {
    let mut combo = Combo {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
        key: 0,
    };
    let mut saw_key = false;

    for part in spec.split('+') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => combo.ctrl = true,
            "alt" => combo.alt = true,
            "shift" => combo.shift = true,
            "meta" | "super" | "win" => combo.meta = true,
            other => {
                if saw_key {
                    return Err(anyhow::anyhow!("'{spec}' names more than one key"));
                }
                combo.key = parse_key(other)
                    .with_context(|| format!("unknown key '{other}' in '{spec}'"))?;
                saw_key = true;
            }
        }
    }
    if !saw_key {
        return Err(anyhow::anyhow!("'{spec}' has no key"));
    }
    Ok(combo)
}

/// Map a key name to its Linux input code.
pub fn parse_key(name: &str) -> Result<u16> {
    // Numpad first: `9` must not match before `Numpad9` is considered, because
    // they are distinct keys.
    // Case-insensitive prefix strip. Matching on a pre-lowercased name against
    // a lowercase prefix works only if the caller already lowercased; doing it
    // here means "Numpad9", "numpad9" and "KP9" all resolve.
    let lowered = name.to_ascii_lowercase();
    let numpad_rest = lowered
        .strip_prefix("numpad")
        .or_else(|| lowered.strip_prefix("kp"));
    if let Some(n) = numpad_rest {
        let key = n.trim();
        return Ok(match key {
            "0" | "ins" => 82,
            "1" | "end" => 79,
            "2" | "down" => 80,
            "3" | "pgdn" | "pagedown" => 81,
            "4" | "left" => 75,
            "5" => 76,
            "6" | "right" => 77,
            "7" | "home" => 71,
            "8" | "up" => 72,
            "9" | "pgup" | "pageup" => 73,
            "." | "del" => 83,
            "+" | "plus" => 78,
            "-" | "minus" => 74,
            "*" | "asterisk" => 55,
            "/" | "slash" => 98,
            "enter" | "return" => 96,
            "=" | "equal" => 117,
            "," | "comma" => 121,
            _ => return Err(anyhow::anyhow!("unknown numpad key '{name}'")),
        });
    }
    Ok(match name.to_ascii_lowercase().as_str() {
        "a" => 30,
        "b" => 48,
        "c" => 46,
        "d" => 32,
        "e" => 18,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "i" => 23,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "m" => 50,
        "n" => 49,
        "o" => 24,
        "p" => 25,
        "q" => 16,
        "r" => 19,
        "s" => 31,
        "t" => 20,
        "u" => 22,
        "v" => 47,
        "w" => 17,
        "x" => 45,
        "y" => 21,
        "z" => 44,
        "0" => 11,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "home" => 102,
        "end" => 107,
        "pageup" => 104,
        "pagedown" => 109,
        "enter" | "return" => 28,
        "space" => 57,
        "tab" => 15,
        "backspace" => 14,
        "escape" | "esc" => 1,
        "insert" => 110,
        "delete" | "del" => 111,
        "printscreen" => 99,
        "menu" => 127,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "," => 51,
        "." => 52,
        "/" => 53,
        "\\" => 43,
        ";" => 39,
        "'" => 40,
        "[" => 26,
        "]" => 27,
        "=" => 13,
        "-" => 12,
        "`" => 41,
        other => return Err(anyhow::anyhow!("unknown key '{other}'")),
    })
}

/// Does a held-modifier state match a combo's requirements?
///
/// Exact, not subset: a combo of `Ctrl+Alt` must not fire on `Ctrl` alone, and
/// must not fire on `Ctrl+Alt+Shift` either. A shortcut that triggers on the
/// wrong modifiers is worse than one that never triggers.
pub fn modifiers_match(mods: &Modifiers, combo: &Combo) -> bool {
    mods.ctrl() == combo.ctrl
        && mods.alt() == combo.alt
        && mods.shift() == combo.shift
        && mods.meta() == combo.meta
}

/// Turn `(spec, command)` pairs into `(spec, Combo, command)` triples.
///
/// Kept separate from the reader so a malformed spec is reported once, at
/// startup, rather than re-derived on every keystroke.
pub fn compile_bindings<C>(bindings: Vec<(String, C)>) -> Vec<(String, Combo, C)> {
    let mut out = Vec::with_capacity(bindings.len());
    for (spec, command) in bindings {
        match parse_combo(&spec) {
            Ok(combo) => out.push((spec, combo, command)),
            Err(e) => warn!("evdev hotkeys: {e} — that action will not fire"),
        }
    }
    out
}

/// Compile the shared `(action, label, spec, command)` table for raw input.
///
/// The action name and label are D-Bus concerns; only the spec is needed here,
/// so they are dropped rather than carried through the reader.
fn compile_table(
    table: &[(&'static str, &'static str, String, Command)],
) -> Vec<(String, Combo, Command)> {
    let mut out = Vec::with_capacity(table.len());
    for (_, label, spec, command) in table {
        match parse_combo(spec) {
            Ok(combo) => out.push((format!("{label} ({spec})"), combo, command.clone())),
            Err(e) => warn!("evdev hotkeys: {e} — '{label}' will not fire"),
        }
    }
    out
}

/// Read the keyboard and emit the index of each matching binding.
///
/// Sending an index rather than the command itself keeps this module free of
/// any knowledge of what a hotkey does, and lets the caller dispatch in the
/// same way it dispatches a hotkey that arrived over D-Bus.
pub fn spawn_reader<C: Clone + Send + 'static>(
    bindings: Vec<(String, Combo, C)>,
    tx: Sender<(usize, C)>,
) {
    if bindings.is_empty() {
        warn!("evdev hotkeys: no usable bindings");
        return;
    }
    // One reader thread PER keyboard node. A desktop routinely has several
    // `-event-kbd` devices (main keyboard, USB switch, mouse media keys) and
    // hotkeys can arrive from any of them; each thread keeps its own modifier
    // state because modifier tracking is per physical device.
    let keyboards = find_keyboards();
    if keyboards.is_empty() {
        warn!("evdev hotkeys: no keyboard node found in /dev/input/by-id");
        return;
    }
    for path in keyboards {
        let bindings = bindings.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut file = match OpenOptions::new().read(true).open(&path) {
                Ok(f) => f,
                Err(e) => {
                    warn!("evdev hotkeys: cannot open {}: {e}", path.display());
                    return;
                }
            };
            info!(
                "evdev hotkeys: reading {} ({} binding(s))",
                path.display(),
                bindings.len()
            );

            let mut mods = Modifiers::default();
            let mut buf = [0u8; 512];

            loop {
                let n = match file.read(&mut buf) {
                    // The node is non-blocking, so EAGAIN arrives constantly.
                    // Sleeping briefly keeps this from spinning the CPU.
                    Ok(0) | Err(_) => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Ok(n) => n,
                };
                let mut off = 0usize;
                while off + EVENT_SIZE <= n {
                    let raw: [u8; EVENT_SIZE] = match buf[off..off + EVENT_SIZE].try_into() {
                        Ok(a) => a,
                        Err(_) => break,
                    };
                    off += EVENT_SIZE;
                    let ev = InputEvent {
                        time_sec: i64::from_ne_bytes(raw[0..8].try_into().unwrap()),
                        time_usec: i64::from_ne_bytes(raw[8..16].try_into().unwrap()),
                        kind: u16::from_ne_bytes(raw[16..18].try_into().unwrap()),
                        code: u16::from_ne_bytes(raw[18..20].try_into().unwrap()),
                        value: i32::from_ne_bytes(raw[20..24].try_into().unwrap()),
                    };
                    if ev.kind != EV_KEY {
                        continue;
                    }
                    // Autorepeat (value 2) must not re-trigger a shortcut.
                    if std::env::var_os("SSOLED_EVDEV_TRACE").is_some() {
                        log::info!("evdev raw: code={} value={}", ev.code, ev.value);
                    }
                    if ev.value != 1 && ev.value != 0 {
                        continue;
                    }
                    let pressed = ev.value == 1;

                    if mods.apply(ev.code, pressed) {
                        continue;
                    }
                    if !pressed {
                        continue;
                    }
                    for (idx, (spec, combo, command)) in bindings.iter().enumerate() {
                        if combo.key == ev.code && modifiers_match(&mods, combo) {
                            info!("evdev hotkey fired: {spec}");
                            if tx.send((idx, command.clone())).is_err() {
                                return;
                            }
                            break;
                        }
                    }
                }
            }
        });
    }
}

/// Compile `bindings` into parsed combos, start the reader, and dispatch.
///
/// Returns `true` when the raw-input path is live, so the caller can skip the
/// D-Bus/X11 backends rather than run alongside — two live paths would deliver
/// every shortcut twice.
pub fn spawn_and_dispatch(
    sender: tokio::sync::broadcast::Sender<Command>,
    bindings: &HotkeyBindings,
) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Command)>();
    let table = command_table(bindings);

    // Compile FIRST, then dispatch against the compiled list. An earlier
    // version numbered matches against the compiled list but resolved the
    // number against the raw table. `compile_table` drops specs it cannot
    // parse -- an action can ship with an empty spec -- so the two lists
    // have different lengths and every action past the dropped entry ran its
    // NEIGHBOUR: Ctrl+Alt+Numpad4 scrolled down, Ctrl+Alt+Numpad6 scrolled
    // left. The offset was invisible because both lists are positionally
    // ordered and nothing errored.
    // A combo claimed by two actions is resolved by table order, so the second
    // one can never fire. That is invisible at runtime -- the shortcut simply
    // does nothing -- so it is reported once here instead. Two same-combo
    // bindings shipped together once and were shadowed this way: the loser's
    // role was served elsewhere in the scheduler, so nothing else broke.
    for (i, (action, _, spec, _)) in table.iter().enumerate() {
        if let Some((_, _, earlier, _)) = table[..i]
            .iter()
            .find(|(_, _, s, _)| s == spec && !s.is_empty())
        {
            warn!(
                "evdev hotkeys: '{action}' ({spec}) is also bound to '{earlier}'; '{action}' will \
                 never fire"
            );
        }
    }

    let compiled = compile_table(&table);
    if compiled.is_empty() || find_keyboard().is_none() {
        return false;
    }
    spawn_reader(compiled, tx);

    std::thread::spawn(move || {
        while let Ok((_idx, command)) = rx.recv() {
            // A send error only means nobody is listening yet.
            let _ = sender.send(command);
        }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_and_top_row_are_different_keys() {
        // The whole reason Numpad is parsed separately: `9` is KEY_9, not
        // KEY_KP9, and a binding for one must not fire on the other.
        assert_eq!(parse_key("9").unwrap(), 10);
        assert_eq!(parse_key("Numpad9").unwrap(), 73);
        assert_ne!(parse_key("9").unwrap(), parse_key("Numpad9").unwrap());
    }

    #[test]
    fn combos_parse_the_bindings_in_use() {
        let c = parse_combo("Ctrl+Alt+Numpad9").unwrap();
        assert!(c.ctrl && c.alt && !c.shift && !c.meta);
        assert_eq!(c.key, 73);

        let d = parse_combo("Ctrl+Alt+Numpad.").unwrap();
        assert_eq!(d.key, 83);

        let e = parse_combo("Ctrl+Alt+Up").unwrap();
        assert_eq!(e.key, 103);

        let f = parse_combo("Ctrl+Shift+Numpad *").unwrap();
        assert!(f.ctrl && f.shift && !f.alt);
    }

    #[test]
    fn a_spec_without_a_key_is_rejected() {
        assert!(parse_combo("Ctrl+Alt").is_err());
        assert!(parse_combo("").is_err());
        assert!(parse_combo("Ctrl+Nonsense").is_err());
    }

    /// Modifiers must match EXACTLY. A shortcut firing on the wrong modifiers
    /// is worse than one that never fires.
    #[test]
    fn modifiers_match_exactly() {
        let mut m = Modifiers::default();
        let ctrl_alt = parse_combo("Ctrl+Alt+Numpad9").unwrap();
        let ctrl_only = parse_combo("Ctrl+Numpad9").unwrap();
        let alt_only = parse_combo("Alt+Numpad9").unwrap();

        // Nothing held: matches neither.
        assert!(!modifiers_match(&m, &ctrl_alt));
        assert!(!modifiers_match(&m, &ctrl_only));

        // Ctrl alone matches the Ctrl binding and nothing more.
        m.ctrl_left = true;
        assert!(modifiers_match(&m, &ctrl_only));
        assert!(!modifiers_match(&m, &ctrl_alt));

        // Rule: the held set must EQUAL the binding's set. Ctrl+Alt matches
        // the Ctrl+Alt binding. It does not match the Ctrl-only binding (Alt
        // is held but not named) nor the Alt-only binding (Ctrl is held but
        // not named). Either behaviour would let one binding steal another's
        // keystroke.
        m.alt_left = true;
        assert!(modifiers_match(&m, &ctrl_alt));
        assert!(!modifiers_match(&m, &ctrl_only));
        assert!(!modifiers_match(&m, &alt_only));
    }

    /// An EXTRA modifier must prevent a match. `Ctrl+Alt+Numpad9` must not fire
    /// when Shift is also held.
    #[test]
    fn extra_modifiers_block_the_match() {
        let mut m = Modifiers::default();
        m.ctrl_right = true;
        m.alt_right = true;
        let combo = parse_combo("Ctrl+Alt+Numpad9").unwrap();
        assert!(modifiers_match(&m, &combo));

        m.shift_left = true;
        assert!(
            !modifiers_match(&m, &combo),
            "Shift held must prevent a Ctrl+Alt combo"
        );
    }

    /// Left and right are tracked separately but both satisfy the requirement —
    /// this is what makes the right-hand Ctrl usable.
    #[test]
    fn either_side_satisfies_a_modifier() {
        let mut m = Modifiers::default();
        let combo = parse_combo("Ctrl+Alt+Numpad9").unwrap();

        m.ctrl_right = true;
        m.alt_right = true;
        assert!(
            modifiers_match(&m, &combo),
            "right-hand modifiers must work"
        );

        m = Modifiers::default();
        m.ctrl_left = true;
        m.alt_left = true;
        assert!(modifiers_match(&m, &combo), "left-hand modifiers must work");
    }

    /// Autorepeat must not toggle a modifier off while it is still held.
    #[test]
    fn autorepeat_does_not_change_modifier_state() {
        let mut m = Modifiers::default();
        m.apply(KEY_LEFTCTRL, true);
        assert!(m.ctrl_left);
        // value == 2 is filtered by the caller, but apply() must also be safe
        // if it ever sees one: it only acts on an explicit pressed flag.
        m.apply(KEY_LEFTCTRL, true);
        assert!(m.ctrl_left, "repeat must not release the modifier");
        m.apply(KEY_LEFTCTRL, false);
        assert!(!m.ctrl_left);
    }

    #[test]
    fn non_modifier_keys_are_not_treated_as_modifiers() {
        let mut m = Modifiers::default();
        assert!(!m.apply(30, true), "KEY_A must not be a modifier");
        assert_eq!(m, Modifiers::default());
    }

    /// Two actions on one combo is a silent failure: table order decides, and
    /// the loser can never fire. Two same-combo bindings shipped together
    /// once and were shadowed exactly this way -- the shortcut appeared dead
    /// with nothing in the log to say why.
    #[test]
    fn no_two_actions_share_a_combo() {
        let b = HotkeyBindings::default();
        let table = crate::hotkey::command_table(&b);
        let mut seen: Vec<(String, &str)> = Vec::new();
        for (action, _, spec, _) in &table {
            if spec.is_empty() {
                continue;
            }
            if let Some((_, earlier)) = seen.iter().find(|(_, s)| s == spec) {
                panic!("'{action}' and '{earlier}' both bind {spec}; the later one never fires");
            }
            seen.push((spec.clone(), action));
        }
    }

    /// Every non-empty spec must parse, and map to a distinct input code pair.
    #[test]
    fn shipped_bindings_parse_and_differ() {
        let b = HotkeyBindings::default();
        let table = crate::hotkey::command_table(&b);
        let mut keys: Vec<(u16, bool, bool, bool, bool)> = Vec::new();
        for (action, _, spec, _) in &table {
            if spec.is_empty() {
                continue;
            }
            let c = parse_combo(spec)
                .unwrap_or_else(|e| panic!("{action} spec {spec:?} does not parse: {e}"));
            keys.push((c.key, c.ctrl, c.alt, c.shift, c.meta));
        }
        let mut sorted = keys.clone();
        sorted.sort();
        let before = sorted.len();
        sorted.dedup();
        assert_eq!(
            before,
            sorted.len(),
            "two bindings resolve to the same key+mods"
        );
    }

    /// The keyboard node must be discoverable, or no hotkey can ever fire.
    #[test]
    fn keyboard_is_discoverable() {
        let p = find_keyboard();
        assert!(p.is_some(), "no -event-kbd node found in /dev/input/by-id");
        assert!(
            OpenOptions::new().read(true).open(p.unwrap()).is_ok(),
            "the discovered keyboard node must be readable"
        );
    }

    /// Every binding the config ships with must parse. A typo here would
    /// silently disable one hotkey.
    #[test]
    fn all_default_bindings_parse() {
        for spec in [
            "Ctrl+Shift+Numpad /",
            "Ctrl+Shift+Numpad *",
            "Ctrl+Shift+Numpad -",
            "Ctrl+Alt+Left",
            "Ctrl+Alt+Right",
            "Ctrl+Alt+Up",
            "Ctrl+Alt+Down",
            "Ctrl+Alt+Numpad0",
            "Ctrl+Alt+Numpad.",
            "Ctrl+Alt+Numpad8",
            "Ctrl+Alt+Numpad9",
            "Ctrl+Alt+Numpad5",
            "Ctrl+Alt+Numpad4",
            "Ctrl+Alt+Numpad6",
        ] {
            parse_combo(spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
        }
    }
}
