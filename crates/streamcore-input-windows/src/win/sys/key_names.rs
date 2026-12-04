//! Key names from a keyboard layout's own file. `GetKeyNameTextW` has no layout parameter: it
//! names keys in the calling thread's active layout, and activating another layout is tied to
//! owning the focused window since Windows 8. So the names are read where it reads them, the
//! layout file's `KBDTABLES` (`KbdLayerDescriptor`), and found by the same rule
//! ([`key_name`]); no layout is activated anywhere.

use crate::key_labels::{NameTable, key_name};
use crate::layout::KeyLayout;
use crate::win::sys::layout::Win32Layout;

/// The name of each scan code (0xE0xx for an extended key) in `layout`, `None` where the layout
/// has none. All `None` when the layout's file cannot be read (see [`read_table`]).
pub fn key_names(layout: &Win32Layout, scans: &[u16]) -> Vec<Option<String>> {
    let Some(table) = layout.layout_file().and_then(|file| read_table(&file)) else {
        return vec![None; scans.len()];
    };
    scans
        .iter()
        .map(|scan| {
            key_name(&table, *scan, |scan| {
                layout.vk_to_char(layout.vk_from_scan(scan))
            })
        })
        .collect()
}

#[cfg(target_pointer_width = "64")]
mod tables {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{HSTRING, s};

    use crate::key_labels::NameTable;

    /// The start of `KBDTABLES` (kbd.h), up to the fields read here; the rest of the structure
    /// is never touched. A 64-bit layout file's pointers are plain 64-bit pointers.
    #[repr(C)]
    struct KbdTables {
        _char_modifiers: *const c_void,
        _vk_to_wchar: *const c_void,
        _dead_key: *const c_void,
        key_names: *const VscName,
        key_names_ext: *const VscName,
        key_names_dead: *const *const u16,
    }

    /// `VSC_LPWSTR`: a scan code and its name. A list ends with a zero scan code.
    #[repr(C)]
    struct VscName {
        vsc: u8,
        name: *const u16,
    }

    /// No list or name in a layout file comes near this; it bounds every walk.
    const LIMIT: usize = 512;

    /// A layout file loaded for the read, unloaded when dropped.
    struct Library(HMODULE);

    impl Drop for Library {
        fn drop(&mut self) {
            // SAFETY: the module was loaded by `read` and is unloaded exactly once; nothing
            // read from it is used after this.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }

    /// A NUL-terminated string in the loaded file, copied out. `None` for a null pointer, text
    /// that is not UTF-16, or one longer than [`LIMIT`].
    ///
    /// # Safety
    ///
    /// `text` is null or points to a NUL-terminated UTF-16 string that stays mapped for the call.
    unsafe fn string(text: *const u16) -> Option<String> {
        if text.is_null() {
            return None;
        }
        let mut units = Vec::new();
        for at in 0..LIMIT {
            // SAFETY: the caller guarantees a NUL-terminated string; the walk stops at the NUL.
            let unit = unsafe { *text.add(at) };
            if unit == 0 {
                return String::from_utf16(&units).ok();
            }
            units.push(unit);
        }
        None
    }

    /// The names of one `VSC_LPWSTR` list.
    ///
    /// # Safety
    ///
    /// `list` is null or points to such a list, ended by a zero scan code, in a loaded layout file.
    unsafe fn names(list: *const VscName) -> Vec<(u8, String)> {
        let mut names = Vec::new();
        if list.is_null() {
            return names;
        }
        for at in 0..LIMIT {
            // SAFETY: the caller guarantees the list; the walk stops at its end.
            let entry = unsafe { &*list.add(at) };
            if entry.vsc == 0 || entry.name.is_null() {
                break;
            }
            // SAFETY: a name in the list is a NUL-terminated string in the same file.
            if let Some(name) = unsafe { string(entry.name) } {
                names.push((entry.vsc, name));
            }
        }
        names
    }

    /// Loads the layout file `file` (a plain file name) from the system folder and copies its
    /// key names out. `None` when it cannot be loaded or has no `KbdLayerDescriptor`.
    pub(super) fn read(file: &str) -> Option<NameTable> {
        // SAFETY: a NUL-terminated file name that outlives the call, searched for in the system
        // folder only. A layout file is a data DLL with no initialization of note.
        let module =
            unsafe { LoadLibraryExW(&HSTRING::from(file), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .ok()?;
        let _library = Library(module);
        // SAFETY: a NUL-terminated export name, looked up in the module just loaded.
        let descriptor = unsafe { GetProcAddress(module, s!("KbdLayerDescriptor")) }?;
        // SAFETY: `KbdLayerDescriptor` takes no arguments and returns a pointer to the file's
        // static `KBDTABLES`, which is what the integer it returns holds.
        let tables = unsafe { descriptor() } as *const KbdTables;
        if tables.is_null() {
            return None;
        }
        // SAFETY: `tables` points to the file's `KBDTABLES`, mapped until `_library` drops at
        // the end of this function; only the leading fields declared above are read.
        let tables = unsafe { &*tables };
        // SAFETY: each list is null or a list of the kind `names` reads, in the same file.
        let (plain, extended) = unsafe { (names(tables.key_names), names(tables.key_names_ext)) };
        let mut dead = Vec::new();
        if !tables.key_names_dead.is_null() {
            for at in 0..LIMIT {
                // SAFETY: a null-terminated array of string pointers in the same file; the walk
                // stops at the null.
                let entry = unsafe { *tables.key_names_dead.add(at) };
                if entry.is_null() {
                    break;
                }
                // SAFETY: each entry is a NUL-terminated string in the same file.
                if let Some(name) = unsafe { string(entry) } {
                    dead.push(name);
                }
            }
        }
        // Everything was copied out; the file is unloaded when `_library` drops.
        Some(NameTable {
            plain,
            extended,
            dead,
        })
    }
}

/// The key names a layout file lists. `None` in a 32-bit build: a 32-bit process on 64-bit
/// Windows gets layout files built with 64-bit pointers in their tables, laid out unlike its own.
fn read_table(file: &str) -> Option<NameTable> {
    #[cfg(target_pointer_width = "64")]
    {
        tables::read(file)
    }
    #[cfg(not(target_pointer_width = "64"))]
    {
        let _ = file;
        None
    }
}

/// For the tests: the names `GetKeyNameTextW` gives on the calling thread, in its active layout,
/// which needs no activation; and that layout's handle value.
#[cfg(test)]
pub fn calling_thread_names(scans: &[u16]) -> (usize, Vec<Option<String>>) {
    use crate::key_labels::key_name_param;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyNameTextW, GetKeyboardLayout};

    // SAFETY: returns the calling thread's layout handle; no other effect.
    let layout = unsafe { GetKeyboardLayout(0) }.0 as usize;
    let names = scans
        .iter()
        .map(|scan| {
            let mut buffer = [0u16; 64];
            // SAFETY: the parameter is a key-message lParam built from a scan code, and
            // `buffer` is the slice the call writes at most its length (with the NUL) into.
            let written = unsafe { GetKeyNameTextW(key_name_param(*scan), &mut buffer) };
            let length = usize::try_from(written).ok().filter(|n| *n > 0)?;
            String::from_utf16(buffer.get(..length)?).ok()
        })
        .collect();
    (layout, names)
}
