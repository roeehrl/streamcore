//! What bringing a window forward needs beyond the desktop reads: the threads behind windows,
//! attaching the calling thread's input to another thread's for a moment, whether a window
//! responds or is cloaked, and the posted raise and restore. A [`WindowId`] is a window handle kept as a
//! number; a stale one only makes these calls find nothing.

use std::ffi::c_void;

use crate::desktop::WindowId;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, HWND_TOP, IsHungAppWindow, SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_RESTORE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageTimeoutW, SetWindowPos,
    ShowWindowAsync, WM_NULL,
};

/// How long a window's thread has to answer [`responds`]'s message.
const RESPONSE_TIMEOUT_MS: u32 = 250;

fn handle(window: WindowId) -> HWND {
    HWND(window.0 as *mut c_void)
}

/// The thread that created a window; 0 for a window that is gone.
pub fn window_thread(window: WindowId) -> u32 {
    // SAFETY: a query on a window handle; it returns 0 for one that names no window.
    unsafe { GetWindowThreadProcessId(handle(window), None) }
}

/// `IsHungAppWindow`: Windows considers the window's thread not responding (it has not taken
/// its messages for several seconds).
pub fn is_hung(window: WindowId) -> bool {
    // SAFETY: a query on a window handle; false for one that names no window.
    unsafe { IsHungAppWindow(handle(window)) }.as_bool()
}

/// Whether the window's thread takes its messages now: not [`is_hung`], and a `WM_NULL` sent to
/// it is answered within [`RESPONSE_TIMEOUT_MS`] (`SendMessageTimeoutW` with `SMTO_ABORTIFHUNG`,
/// and `SMTO_BLOCK` so the calling thread handles nothing else meanwhile). This catches a thread
/// that stopped responding too recently for `IsHungAppWindow`, which waits several seconds.
pub fn responds(window: WindowId) -> bool {
    if is_hung(window) {
        return false;
    }
    let mut answer = 0usize;
    // SAFETY: a message with no parameters to a window handle, bounded by the timeout; `answer`
    // is a live usize the call writes. It fails harmlessly for a handle that names no window.
    let sent = unsafe {
        SendMessageTimeoutW(
            handle(window),
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            RESPONSE_TIMEOUT_MS,
            Some(&mut answer),
        )
    };
    sent.0 != 0
}

/// Whether the desktop window manager cloaks the window (`DWMWA_CLOAKED`): it is on another
/// virtual desktop, or the shell or its app hides it while it is nominally visible. False when
/// that cannot be read.
pub fn is_cloaked(window: WindowId) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a live u32 the call writes at most `size_of::<u32>()` bytes into, the
    // size this attribute has; it fails harmlessly for a handle that names no window.
    let read = unsafe {
        DwmGetWindowAttribute(
            handle(window),
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    read.is_ok() && cloaked != 0
}

/// The calling thread's input attached to another thread's (`AttachThreadInput`). Detached
/// when dropped, so an attachment never outlives the step that needed it.
pub struct Attached {
    own: u32,
    other: u32,
}

impl Attached {
    /// Attaches the calling thread's input to `thread`'s. `None` when there is nothing to do
    /// (no thread, or the calling thread itself) or Windows refused.
    pub fn to(thread: u32) -> Option<Self> {
        // SAFETY: the call takes no arguments and returns the calling thread's ID.
        let own = unsafe { GetCurrentThreadId() };
        if thread == 0 || thread == own {
            return None;
        }
        // SAFETY: attaching two thread IDs' input; it fails harmlessly for a thread that is
        // gone or has no message queue, and a success is undone in `drop`.
        let attached = unsafe { AttachThreadInput(own, thread, true) }.as_bool();
        attached.then_some(Self { own, other: thread })
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        // SAFETY: detaches exactly the attachment `to` made, once.
        let _ = unsafe { AttachThreadInput(self.own, self.other, false) };
    }
}

/// Raises a window to the top of the Z order without activating it, posted to the window's
/// thread (`SWP_ASYNCWINDOWPOS`) so the caller never waits for it.
pub fn raise(window: WindowId) {
    // SAFETY: a request on a window handle with a predefined insert-after value; it fails
    // harmlessly for a handle that names no window.
    let _ = unsafe {
        SetWindowPos(
            handle(window),
            Some(HWND_TOP),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    };
}

/// Posts a restore to a minimized window (`ShowWindowAsync(SW_RESTORE)`, so the caller never
/// waits for the window's thread).
pub fn restore(window: WindowId) {
    // SAFETY: posts a show command to a window handle; nothing happens for one that names none.
    let _ = unsafe { ShowWindowAsync(handle(window), SW_RESTORE) };
}
