//! Labels a host shows for keys in its own interface (a shortcut list, a key it asks the user to
//! press), in the language of the layout the keys go to:
//!
//! - **Key names** as Windows shows them on that layout (what `GetKeyNameTextW` answers on a
//!   thread with that layout): "Strg" and "Entf" on a German layout where a US one says "Ctrl"
//!   and "Delete". By HID usage, for every key with a scan code, the modifiers included. Read
//!   from the layout's own file, so no layout is activated anywhere and it works the same from a
//!   host in the background (see [`layout_key_labels`]).
//! - **AltGr characters**: what each character key types with AltGr (Ctrl and Alt), alone and
//!   with Shift, so a host can label "@" on a German layout as AltGr+Q. [`layout_info`] labels
//!   only the plain and shifted characters; these are the rest.
//!
//! The rules (which keys, the name call's parameter, how a name is found in a layout's tables,
//! how the labels are put together) are portable and tested on every platform; the reads are
//! built on Windows only.
//!
//! [`layout_info`]: crate::desktop::layout_info

use std::collections::BTreeMap;

use streamcore_input::NamedKey;

use crate::desktop::{LayoutId, labelled_keys};
use crate::keys;
use crate::layout::KeyLayout;

/// The labels of one layout's keys, by HID usage.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyLabels {
    /// Each key's name as Windows shows it on the layout ("Strg", "Entf", "Q"). Keys the layout
    /// gives no name are left out.
    pub names: BTreeMap<u16, String>,
    /// What each of [`labelled_keys`] types with AltGr, and with Shift and AltGr; an empty string
    /// where it types nothing, and a key with neither left out. A dead key is labelled with its
    /// accent. Empty for a layout without AltGr (US).
    pub alt_gr: BTreeMap<u16, [String; 2]>,
}

impl KeyLabels {
    /// The name of a named key on this layout.
    pub fn name(&self, key: NamedKey) -> Option<&str> {
        self.names.get(&key.hid()).map(String::as_str)
    }

    /// The key that types `character` with AltGr, and whether Shift is needed too: (HID usage,
    /// shift). The first such key by HID usage; `None` when no key types it with AltGr.
    pub fn alt_gr_key(&self, character: &str) -> Option<(u16, bool)> {
        self.alt_gr.iter().find_map(|(hid, [plain, shifted])| {
            if plain == character {
                Some((*hid, false))
            } else {
                (shifted == character).then_some((*hid, true))
            }
        })
    }
}

/// The keys that get a name: every HID usage with a scan code (letters, digits, punctuation,
/// the function, editing and navigation keys, the keypad and the modifiers). Pause has no
/// single scan code and is not among them.
pub fn named_keys() -> impl Iterator<Item = u16> {
    (0x04..=0xE7).filter(|hid| keys::hid_to_scan(*hid) != 0)
}

/// The parameter `GetKeyNameTextW` takes for a scan code (0xE0xx for an extended key), as a key
/// message's lParam carries it: the scan code in bits 16 to 23 and the extended flag in bit 24.
/// Bit 25 ("do not care") stays clear, so the left and right keys of a pair keep their own names.
pub fn key_name_param(scan: u16) -> i32 {
    let code = i32::from(scan & 0xFF) << 16;
    if scan & 0xFF00 == 0xE000 {
        code | (1 << 24)
    } else {
        code
    }
}

/// The key names a keyboard layout file lists (its `KBDTABLES`): names by scan code for keys
/// without and with the E0 prefix (`pKeyNames`, `pKeyNamesExt`), and the names of its dead keys,
/// each the accent followed by its name (`pKeyNamesDead`: "´" then "AKUT").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct NameTable {
    pub(crate) plain: Vec<(u8, String)>,
    pub(crate) extended: Vec<(u8, String)>,
    pub(crate) dead: Vec<String>,
}

/// `MapVirtualKeyExW`'s answer for `MAPVK_VK_TO_CHAR` marks a dead key with its top bit.
const DEAD_KEY_BIT: u32 = 0x8000_0000;

/// A key's name the way `GetKeyNameTextW` finds it in the layout: the name the table lists for
/// its scan code (0xE0xx for an extended key, looked up among the extended names); else, for a
/// key that types a character, that character as `MapVirtualKeyExW(MAPVK_VK_TO_CHAR)` gives it
/// (`character`: 0 for none, the top bit set for a dead key), a dead key named by its entry
/// among the dead-key names, or by its accent when it has none.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn key_name(
    table: &NameTable,
    scan: u16,
    character: impl FnOnce(u16) -> u32,
) -> Option<String> {
    let code = (scan & 0xFF) as u8;
    let names = if scan & 0xFF00 == 0xE000 {
        &table.extended
    } else {
        &table.plain
    };
    if let Some((_, name)) = names.iter().find(|(vsc, _)| *vsc == code) {
        return Some(name.clone());
    }
    let answer = character(scan);
    let unit = char::from_u32(answer & 0xFFFF).filter(|c| *c != '\0')?;
    if answer & DEAD_KEY_BIT != 0
        && let Some(entry) = table.dead.iter().find(|entry| entry.starts_with(unit))
    {
        return Some(entry[unit.len_utf8()..].to_owned());
    }
    Some(unit.to_string())
}

/// The layout file a registered layout names ("Layout File": "KBDGR.DLL"), if it is a plain file
/// name ending in `.dll`. It is only ever loaded from the system folder, so a path, or anything
/// else, is refused.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn layout_file_name(value: &str) -> Option<&str> {
    let plain = (5..=64).contains(&value.len())
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && value.to_ascii_lowercase().ends_with(".dll");
    plain.then_some(value)
}

fn usable(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// What each of [`labelled_keys`] types with AltGr on `layout` (see [`KeyLabels::alt_gr`]).
pub fn alt_gr_labels(layout: &dyn KeyLayout) -> BTreeMap<u16, [String; 2]> {
    let mut labels = BTreeMap::new();
    for hid in labelled_keys() {
        let scan = keys::hid_to_scan(hid);
        let vk = layout.vk_from_scan(scan);
        if scan == 0 || vk == 0 {
            continue;
        }
        let plain = usable(layout.alt_gr(vk, scan, false));
        let shifted = usable(layout.alt_gr(vk, scan, true));
        if plain.is_some() || shifted.is_some() {
            labels.insert(
                hid,
                [plain.unwrap_or_default(), shifted.unwrap_or_default()],
            );
        }
    }
    labels
}

/// Puts a layout's labels together: the AltGr characters from `layout`, and the names that
/// `names` gives for the scan codes of [`named_keys`], asked once, in that order.
pub fn describe_keys(
    layout: &dyn KeyLayout,
    names: impl FnOnce(&[u16]) -> Vec<Option<String>>,
) -> KeyLabels {
    let hids: Vec<u16> = named_keys().collect();
    let scans: Vec<u16> = hids.iter().map(|hid| keys::hid_to_scan(*hid)).collect();
    let names = hids
        .into_iter()
        .zip(names(&scans))
        .filter_map(|(hid, name)| Some((hid, usable(name)?)))
        .collect();
    KeyLabels {
        names,
        alt_gr: alt_gr_labels(layout),
    }
}

impl LayoutId {
    /// The layout a raw keyboard layout handle (an `HKL` value) names, for a host that has one
    /// from elsewhere (`GetKeyboardLayoutList`, `LoadKeyboardLayoutW`).
    pub fn from_raw(handle: usize) -> Self {
        Self(handle)
    }

    /// The raw keyboard layout handle (`HKL` value). Valid in this run only.
    pub fn raw(self) -> usize {
        self.0
    }
}

/// The labels of the layout the focused window's keys go to (found as
/// [`focused_layout`](crate::desktop::focused_layout) finds it). `None` when no window is in the
/// foreground. Read as [`layout_key_labels`] reads them. It asks about every key, so poll
/// [`focused_layout_id`](crate::desktop::focused_layout_id) and call this when that changes.
#[cfg(windows)]
pub fn focused_key_labels() -> Option<KeyLabels> {
    let layout = crate::win::sys::layout::focused_window_layout()?;
    Some(read(&layout))
}

/// The labels of a loaded layout. A layout that is not loaded (any more) has no names and no
/// AltGr characters.
///
/// **No layout is activated**, for this thread or any other, so it reads the same whether or not
/// the host owns the focused window. (`GetKeyNameTextW` names keys only in the calling thread's
/// active layout, and since Windows 8 activating a layout is tied to owning the focused window
/// and can apply to the whole system, so it is not used.)
///
/// - **Names**: from the layout's own file, the one its registry entry names under
///   `HKLM\SYSTEM\CurrentControlSet\Control\Keyboard Layouts`, loaded from the system folder
///   for the call and unloaded again; its `KbdLayerDescriptor` export gives the tables
///   `GetKeyNameTextW` reads, and a name is found by its rule: the name listed for the scan
///   code; else the character the key types (`MapVirtualKeyExW` on the layout), a dead key by
///   the name listed for its accent. No names (an empty map) when the layout has no registry
///   entry or file, the file cannot be loaded, or in a 32-bit build, whose layout files may lay
///   their tables out for 64 bits.
/// - **AltGr characters**: `ToUnicodeEx` on the layout, with its flag that leaves the keyboard
///   state alone (0x4, honoured by Windows 10 1607 and later), so asking about a dead key does
///   not leave it pending for the next key the user types.
#[cfg(windows)]
pub fn layout_key_labels(layout: LayoutId) -> KeyLabels {
    read(&crate::win::sys::layout::Win32Layout::from_handle(layout.0))
}

#[cfg(windows)]
fn read(layout: &crate::win::sys::layout::Win32Layout) -> KeyLabels {
    describe_keys(layout, |scans| {
        crate::win::sys::key_names::key_names(layout, scans)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::testing::FakeLayout;

    /// A few keys of a German layout: Q types "@" with AltGr, 7 types "{", and the key beside
    /// the left Shift types "|"; Shift with AltGr types nothing anywhere.
    fn german() -> FakeLayout {
        FakeLayout::new(
            "German",
            &[
                ('q', 0x51, 0x10, 0),
                ('Q', 0x51, 0x10, 1),
                ('@', 0x51, 0x10, 6),
                ('7', 0x37, 0x08, 0),
                ('/', 0x37, 0x08, 1),
                ('{', 0x37, 0x08, 6),
                ('<', 0xE2, 0x56, 0),
                ('>', 0xE2, 0x56, 1),
                ('|', 0xE2, 0x56, 6),
                ('e', 0x45, 0x12, 0),
                ('€', 0x45, 0x12, 6),
                // Ctrl+Alt+Backspace-like controls are not labels.
                ('\u{7f}', 0x5A, 0x15, 6),
                ('z', 0x5A, 0x15, 0),
            ],
        )
    }

    #[test]
    fn the_name_parameter_carries_the_scan_code_and_the_extended_flag() {
        assert_eq!(key_name_param(0x1E), 0x001E_0000); // A
        assert_eq!(key_name_param(0x1D), 0x001D_0000); // left Ctrl
        assert_eq!(key_name_param(0xE01D), 0x011D_0000); // right Ctrl
        assert_eq!(key_name_param(0xE04D), 0x014D_0000); // right arrow
        assert_eq!(key_name_param(0x4D), 0x004D_0000); // keypad 6
        assert_eq!(key_name_param(keys::hid_to_scan(0x58)), 0x011C_0000); // keypad Enter
        // Bit 25 ("do not care") is never set.
        for hid in named_keys() {
            assert_eq!(
                key_name_param(keys::hid_to_scan(hid)) & (1 << 25),
                0,
                "{hid:#x}"
            );
        }
    }

    /// A few of a German layout file's names.
    fn german_names() -> NameTable {
        NameTable {
            plain: vec![
                (0x01, "ESC".to_owned()),
                (0x1D, "STRG".to_owned()),
                (0x4D, "ZEHNERTASTATUR 6".to_owned()),
            ],
            extended: vec![(0x1D, "STRG-RECHTS".to_owned()), (0x53, "ENTF".to_owned())],
            dead: vec!["\u{b4}AKUT".to_owned(), "^ZIRKUMFLEX".to_owned()],
        }
    }

    #[test]
    fn a_name_is_the_tables_then_the_character_then_the_dead_keys_name() {
        let table = german_names();
        let none = |_| 0;
        assert_eq!(key_name(&table, 0x1D, none).as_deref(), Some("STRG"));
        assert_eq!(
            key_name(&table, 0xE01D, none).as_deref(),
            Some("STRG-RECHTS")
        );
        assert_eq!(key_name(&table, 0xE053, none).as_deref(), Some("ENTF"));
        // Keypad 6 and the right arrow share a scan code; the prefix tells them apart.
        assert_eq!(
            key_name(&table, 0x4D, none).as_deref(),
            Some("ZEHNERTASTATUR 6")
        );
        assert_eq!(key_name(&table, 0xE04D, none), None);
        // A character key is named by the character, asked for its own scan code.
        assert_eq!(
            key_name(&table, 0x10, |scan| if scan == 0x10 { 0x51 } else { 0 }).as_deref(),
            Some("Q")
        );
        assert_eq!(key_name(&table, 0x27, |_| 0xD6).as_deref(), Some("\u{d6}"));
        // A dead key by its entry among the dead-key names, or by its accent without one.
        assert_eq!(
            key_name(&table, 0x29, |_| DEAD_KEY_BIT | 0x5E).as_deref(),
            Some("ZIRKUMFLEX")
        );
        assert_eq!(
            key_name(&table, 0x0D, |_| DEAD_KEY_BIT | 0xB4).as_deref(),
            Some("AKUT")
        );
        assert_eq!(
            key_name(&table, 0x0D, |_| DEAD_KEY_BIT | 0x60).as_deref(),
            Some("`")
        );
        // A name in the table wins over the character.
        assert_eq!(key_name(&table, 0x01, |_| 0x1B).as_deref(), Some("ESC"));
        assert_eq!(key_name(&NameTable::default(), 0x01, none), None);
    }

    #[test]
    fn only_a_plain_dll_name_is_a_layout_file() {
        for good in ["KBDGR.DLL", "kbdus.dll", "KBDUSX.DLL", "kbd_a-1.Dll"] {
            assert_eq!(layout_file_name(good), Some(good), "{good:?}");
        }
        for bad in [
            "",
            ".dll",
            "KBDGR",
            "KBDGR.DLL.txt",
            r"C:\Windows\System32\KBDGR.DLL",
            r"..\KBDGR.DLL",
            "sub/KBDGR.DLL",
            "KBD GR.DLL",
            "KBDGR.DLL ",
            "\u{e9}KBD.DLL",
        ] {
            assert_eq!(layout_file_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn every_key_with_a_scan_code_is_named_and_pause_is_not() {
        let named: Vec<u16> = named_keys().collect();
        for hid in [
            0x04, 0x1D, 0x27, 0x29, 0x3A, 0x45, 0x4C, 0x4F, 0x58, 0x64, 0xE0, 0xE6, 0xE7,
        ] {
            assert!(named.contains(&hid), "{hid:#x}");
        }
        for key in [
            NamedKey::Delete,
            NamedKey::PageUp,
            NamedKey::F24,
            NamedKey::KeypadEnter,
        ] {
            assert!(named.contains(&key.hid()), "{key:?}");
        }
        assert!(!named.contains(&0x48), "Pause");
        assert!(!named.contains(&0x03));
    }

    #[test]
    fn names_are_asked_once_for_every_key_and_kept_by_hid_usage() {
        let mut asked = 0;
        let labels = describe_keys(&FakeLayout::us(), |scans| {
            asked += 1;
            scans
                .iter()
                .map(|scan| match *scan {
                    0x1D => Some("Strg".to_owned()),
                    0xE01D => Some("Strg-Rechts".to_owned()),
                    0xE053 => Some("Entf".to_owned()),
                    0x2B => Some("#".to_owned()),
                    // Not a label: empty, or a control character.
                    0x1E => Some(String::new()),
                    0x1C => Some("\r".to_owned()),
                    _ => None,
                })
                .collect()
        });
        assert_eq!(asked, 1);
        assert_eq!(labels.names.get(&0xE0).map(String::as_str), Some("Strg"));
        assert_eq!(
            labels.names.get(&0xE4).map(String::as_str),
            Some("Strg-Rechts")
        );
        assert_eq!(labels.name(NamedKey::Delete), Some("Entf"));
        // The US backslash key and the ISO key beside Return are one key to Windows.
        assert_eq!(labels.names.get(&0x31), labels.names.get(&0x32));
        assert_eq!(labels.names.get(&0x31).map(String::as_str), Some("#"));
        assert!(!labels.names.contains_key(&0x04));
        assert!(!labels.names.contains_key(&0x28));
        assert_eq!(labels.names.len(), 5);
    }

    #[test]
    fn alt_gr_characters_are_labelled_by_physical_key() {
        let labels = describe_keys(&german(), |scans| vec![None; scans.len()]);
        assert_eq!(
            labels.alt_gr,
            BTreeMap::from([
                (0x08, ["€".to_owned(), String::new()]), // the E key
                (0x14, ["@".to_owned(), String::new()]), // the Q key
                (0x24, ["{".to_owned(), String::new()]), // the 7 key
                (0x64, ["|".to_owned(), String::new()]), // beside the left Shift
            ])
        );
        assert_eq!(labels.alt_gr_key("@"), Some((0x14, false)));
        assert_eq!(labels.alt_gr_key("|"), Some((0x64, false)));
        assert_eq!(labels.alt_gr_key("q"), None);
        assert!(labels.names.is_empty());
    }

    #[test]
    fn shift_with_alt_gr_is_its_own_label() {
        let layout = FakeLayout::new(
            "Shifted",
            &[
                ('a', 0x41, 0x1E, 0),
                ('æ', 0x41, 0x1E, 6),
                ('Æ', 0x41, 0x1E, 7),
            ],
        );
        let labels = alt_gr_labels(&layout);
        assert_eq!(labels.get(&0x04), Some(&["æ".to_owned(), "Æ".to_owned()]));
        let labels = KeyLabels {
            alt_gr: labels,
            ..KeyLabels::default()
        };
        assert_eq!(labels.alt_gr_key("Æ"), Some((0x04, true)));
    }

    #[test]
    fn a_layout_without_alt_gr_has_no_alt_gr_labels() {
        assert!(alt_gr_labels(&FakeLayout::us()).is_empty());
    }

    #[test]
    fn a_layout_id_round_trips_its_raw_handle() {
        let id = LayoutId::from_raw(0x0407_0407);
        assert_eq!(id.raw(), 0x0407_0407);
        assert_eq!(id, LayoutId::from_raw(0x0407_0407));
    }

    /// On a real Windows computer: the labels of the focused layout, when there is a desktop.
    /// `examples/key_labels.rs` prints them.
    #[cfg(windows)]
    mod on_windows {
        use super::super::*;

        #[test]
        fn the_focused_layout_names_its_keys() {
            let Some(labels) = focused_key_labels() else {
                println!("focused_key_labels: no window in the foreground");
                return;
            };
            println!("names {:?}", labels.names);
            println!("alt_gr {:?}", labels.alt_gr);
            // Every layout names its letters and Escape.
            assert!(labels.names.contains_key(&0x04));
            assert!(labels.name(NamedKey::Escape).is_some());
        }

        /// The names read from the layout file are the ones `GetKeyNameTextW` gives on a thread
        /// whose layout that is: this one's, which needs no activation.
        #[test]
        fn the_layout_files_names_are_windows_own() {
            let scans: Vec<u16> = named_keys().map(keys::hid_to_scan).collect();
            let (layout, windows) = crate::win::sys::key_names::calling_thread_names(&scans);
            let ours = layout_key_labels(LayoutId::from_raw(layout));
            let theirs = describe_keys(&crate::layout::testing::FakeLayout::us(), |_| windows);
            assert!(!ours.names.is_empty(), "no names for {layout:#x}");
            assert_eq!(ours.names, theirs.names, "layout {layout:#x}");
        }
    }
}
