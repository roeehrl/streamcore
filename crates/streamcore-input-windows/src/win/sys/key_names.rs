//! Key names as Windows shows them (`GetKeyNameTextW`). The call has no layout parameter: it
//! names keys in the calling thread's active layout. So the names of a layout are read on a
//! short-lived thread of their own that activates that layout for itself alone
//! (`ActivateKeyboardLayout` without `KLF_SETFORPROCESS`): no other thread's layout, and nothing
//! the user sees, changes, and the activation ends with the thread.

use std::ffi::c_void;

use crate::key_labels::key_name_param;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ACTIVATE_KEYBOARD_LAYOUT_FLAGS, ActivateKeyboardLayout, GetKeyNameTextW, GetKeyboardLayout, HKL,
};

/// The name of each scan code (0xE0xx for an extended key) in the layout whose handle value is
/// `layout`, `None` where the layout has none. All `None` when the layout is not loaded (it
/// cannot be activated) or the thread cannot start.
pub fn key_names(layout: usize, scans: &[u16]) -> Vec<Option<String>> {
    let none = || vec![None; scans.len()];
    std::thread::scope(|scope| {
        let names = std::thread::Builder::new()
            .name("key-names".into())
            .spawn_scoped(scope, || read_names(layout, scans));
        names
            .ok()
            .and_then(|thread| thread.join().ok())
            .flatten()
            .unwrap_or_else(none)
    })
}

/// On the thread of its own: activates the layout, then names every scan code. `None` when the
/// thread is not on that layout afterwards.
fn read_names(layout: usize, scans: &[u16]) -> Option<Vec<Option<String>>> {
    let wanted = HKL(layout as *mut c_void);
    // SAFETY: activates a layout handle for the calling thread only (no flags); a handle that
    // names no loaded layout is refused and changes nothing.
    let _ = unsafe { ActivateKeyboardLayout(wanted, ACTIVATE_KEYBOARD_LAYOUT_FLAGS(0)) };
    // SAFETY: returns the calling thread's layout handle; no other effect.
    if unsafe { GetKeyboardLayout(0) } != wanted {
        return None;
    }
    Some(
        scans
            .iter()
            .map(|scan| {
                let mut buffer = [0u16; 64];
                // SAFETY: the parameter is a key-message lParam built from a scan code, and
                // `buffer` is the slice the call writes at most its length (with the NUL) into.
                let written = unsafe { GetKeyNameTextW(key_name_param(*scan), &mut buffer) };
                let length = usize::try_from(written).ok().filter(|n| *n > 0)?;
                String::from_utf16(buffer.get(..length)?).ok()
            })
            .collect(),
    )
}
