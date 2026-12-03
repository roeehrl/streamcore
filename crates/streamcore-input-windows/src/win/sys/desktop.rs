//! Reading the desktop: top-level windows and their processes, where a window is and the
//! monitor it is on, the session's desktops and the Windows version; and the few requests that
//! change a window (bring it to the foreground, restore it, move and size it). Every function
//! takes and returns plain values; a [`WindowId`] is a window handle kept as a number, and a
//! stale one only makes the calls here find nothing.

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use crate::desktop::{
    DpiAwareness, IntegrityRead, PlacementRefusal, RectSpace, WindowId, logical_rect,
};
use crate::geometry::TargetRect;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, HANDLE, HWND, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSActive, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
    GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
    DPI_AWARENESS_CONTEXT_UNAWARE, DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE,
    DPI_AWARENESS_UNAWARE, GetAwarenessFromDpiAwarenessContext, GetDpiForMonitor, GetDpiForSystem,
    GetDpiForWindow, GetWindowDpiAwarenessContext, MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetLastActivePopup, GetShellWindow, GetWindow, GetWindowLongW,
    GetWindowPlacement, GetWindowRect, GetWindowThreadProcessId, InternalGetWindowText,
    IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SET_WINDOW_POS_FLAGS,
    SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, ShowWindowAsync, WINDOWPLACEMENT,
};
use windows::core::{BOOL, PWSTR, w};

fn handle(window: WindowId) -> HWND {
    HWND(window.0 as *mut c_void)
}

fn id(window: HWND) -> Option<WindowId> {
    (!window.is_invalid()).then_some(WindowId(window.0 as isize))
}

fn until_nul(units: &[u16]) -> String {
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// The window in the foreground, if any.
pub fn foreground_window() -> Option<WindowId> {
    // SAFETY: the call takes no arguments and returns a window handle or null.
    id(unsafe { GetForegroundWindow() })
}

/// The process that created a window; `None` for a window that is gone.
pub fn window_process(window: WindowId) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: `pid` is a live u32 the call writes; a handle that names no window yields 0.
    let thread = unsafe { GetWindowThreadProcessId(handle(window), Some(&mut pid)) };
    (thread != 0 && pid != 0).then_some(pid)
}

/// `QueryFullProcessImageNameW` into a buffer of `units`: the path, or the error.
fn image_name(process: HANDLE, units: usize) -> windows::core::Result<Vec<u16>> {
    let mut buffer = vec![0u16; units];
    let mut length = buffer.len() as u32;
    // SAFETY: `process` is a process handle the caller holds open; `buffer` is writable for the
    // `length` units given, and the call sets `length` to the units it wrote, without the NUL.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }?;
    buffer.truncate(length as usize);
    Ok(buffer)
}

/// The full path of a process's executable. Asks for the least access that allows it, which a
/// process may have even to one running elevated.
pub fn process_image(pid: u32) -> Option<PathBuf> {
    // SAFETY: opens a process by ID with query-only access; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    // Twice MAX_PATH holds nearly every path; only a longer one pays for the largest Windows
    // allows (32767 units and a NUL).
    let path = image_name(process, 520).or_else(|error| {
        if error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            image_name(process, 32768)
        } else {
            Err(error)
        }
    });
    // SAFETY: `process` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(process) };
    let path = path.ok()?;
    (!path.is_empty()).then(|| PathBuf::from(OsString::from_wide(&path)))
}

/// A window's class name; empty for a window that is gone.
pub fn class_name(window: WindowId) -> String {
    // A class name is at most 256 characters.
    let mut buffer = [0u16; 260];
    // SAFETY: `buffer` is the slice the call writes at most its length into, NUL-terminated; a
    // handle that names no window yields 0.
    let length = unsafe { GetClassNameW(handle(window), &mut buffer) };
    let length = usize::try_from(length).unwrap_or(0).min(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// The shell's desktop window (`GetShellWindow`), if a shell is running.
pub fn shell_window() -> Option<WindowId> {
    // SAFETY: the call takes no arguments and returns a window handle or null.
    id(unsafe { GetShellWindow() })
}

/// A window's title, without sending the window a message: `InternalGetWindowText` copies the
/// text Windows keeps for the window, so a window that has stopped responding cannot stall the
/// caller. Titles longer than the buffer are cut.
pub fn window_title(window: WindowId) -> String {
    let mut buffer = [0u16; 512];
    // SAFETY: `buffer` is the slice the call writes at most its length into, NUL-terminated; a
    // handle that names no window yields 0.
    let length = unsafe { InternalGetWindowText(handle(window), &mut buffer) };
    let length = usize::try_from(length).unwrap_or(0).min(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

/// `IsWindow`: the handle names a window that exists.
pub fn is_window(window: WindowId) -> bool {
    // SAFETY: the call takes any value and says whether it names a window.
    unsafe { IsWindow(Some(handle(window))) }.as_bool()
}

/// `IsWindowVisible`.
pub fn is_visible(window: WindowId) -> bool {
    // SAFETY: a query on a window handle; false for one that names no window.
    unsafe { IsWindowVisible(handle(window)) }.as_bool()
}

/// `IsIconic`: the window is minimized.
pub fn is_minimized(window: WindowId) -> bool {
    // SAFETY: a query on a window handle; false for one that names no window.
    unsafe { IsIconic(handle(window)) }.as_bool()
}

/// DWM hides the window although it counts as visible (`DWMWA_CLOAKED` is not zero).
pub fn is_cloaked(window: WindowId) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: DWMWA_CLOAKED writes one DWORD, and `cloaked` is a live u32 of the size given.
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

/// The window's rectangle as DWM draws it (`DWMWA_EXTENDED_FRAME_BOUNDS`), as
/// `[left, top, right, bottom]` in physical desktop pixels whatever the caller's DPI awareness.
/// `None` for a window that is gone or that DWM does not compose.
pub fn frame_bounds(window: WindowId) -> Option<[i32; 4]> {
    let mut rect = RECT::default();
    // SAFETY: DWMWA_EXTENDED_FRAME_BOUNDS writes one RECT, and `rect` is a live RECT of the
    // size given.
    unsafe {
        DwmGetWindowAttribute(
            handle(window),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .ok()?;
    Some([rect.left, rect.top, rect.right, rect.bottom])
}

/// Runs `read` with the calling thread in a per-monitor-aware DPI context, so window and
/// monitor rectangles read (or set) in it are in physical desktop pixels, and puts the thread's
/// own context back before returning.
///
/// The context asked for is per-monitor v2, which Windows has from 10 1703; an older one
/// refuses it (the call returns null and changes nothing) and is asked for per-monitor v1
/// instead. If that is refused too the thread's context stays as it is, and `read` works in
/// whatever units the calling thread already uses.
fn in_physical_pixels<T>(read: impl FnOnce() -> T) -> T {
    in_context(
        &[
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
        ],
        |_| read(),
    )
}

/// Runs `run` with the calling thread in the first of `contexts` Windows accepts, and puts the
/// thread's own context back before returning. `run` is told whether one was accepted; if none
/// was, the thread's context stays as it is.
fn in_context<T>(contexts: &[DPI_AWARENESS_CONTEXT], run: impl FnOnce(bool) -> T) -> T {
    let mut before = DPI_AWARENESS_CONTEXT::default();
    for context in contexts {
        // SAFETY: changes only the calling thread's DPI awareness context and returns the one
        // it had (null when the context asked for is refused, and then nothing changed); a
        // context that was replaced is restored below on every path.
        before = unsafe { SetThreadDpiAwarenessContext(*context) };
        if !before.is_invalid() {
            break;
        }
    }
    let value = run(!before.is_invalid());
    if !before.is_invalid() {
        // SAFETY: restores the context this thread had before this function changed it.
        unsafe { SetThreadDpiAwarenessContext(before) };
    }
    value
}

/// The window's client area as `[left, top, right, bottom]` in physical desktop pixels: read
/// under a per-monitor-aware thread context (see [`in_physical_pixels`]). `None` for a window
/// that is gone.
pub fn client_bounds(window: WindowId) -> Option<[i32; 4]> {
    in_physical_pixels(|| {
        let mut rect = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: `rect` is a live RECT the call writes; it fails for a handle that names no
        // window.
        let read = unsafe { GetClientRect(handle(window), &mut rect) }.is_ok()
            // SAFETY: `origin` is a live POINT the call reads and writes; it returns false for a
            // handle that names no window.
            && unsafe { ClientToScreen(handle(window), &mut origin) }.as_bool();
        read.then(|| {
            [
                origin.x,
                origin.y,
                origin.x.saturating_add(rect.right),
                origin.y.saturating_add(rect.bottom),
            ]
        })
    })
}

/// The window's outer rectangle (`GetWindowRect`: the frame, the invisible resize borders
/// around it and nothing else) as `[left, top, right, bottom]` in physical desktop pixels, read
/// under a per-monitor-aware thread context. `None` for a window that is gone.
pub fn window_rect(window: WindowId) -> Option<[i32; 4]> {
    in_physical_pixels(|| {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a live RECT the call writes; it fails for a handle that names no
        // window.
        unsafe { GetWindowRect(handle(window), &mut rect) }.ok()?;
        Some([rect.left, rect.top, rect.right, rect.bottom])
    })
}

/// The window's outer size (`GetWindowRect`) in whatever units the calling thread uses, with no
/// change of DPI context: for telling a window with no area, which has none in any units.
/// `None` for a window that is gone.
pub fn outer_size_unscaled(window: WindowId) -> Option<(i64, i64)> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live RECT the call writes; it fails for a handle that names no window.
    unsafe { GetWindowRect(handle(window), &mut rect) }.ok()?;
    Some((
        i64::from(rect.right) - i64::from(rect.left),
        i64::from(rect.bottom) - i64::from(rect.top),
    ))
}

/// The size of the window's normal (restored) rectangle (`GetWindowPlacement`'s
/// `rcNormalPosition`), in whatever units the calling thread uses, with no change of DPI
/// context: what a minimized window had before it was minimized. Read without sending the
/// window a message. `None` for a window that is gone.
pub fn normal_size_unscaled(window: WindowId) -> Option<(i64, i64)> {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: `placement` is a live WINDOWPLACEMENT with its length set, which the call fills;
    // it fails for a handle that names no window.
    unsafe { GetWindowPlacement(handle(window), &mut placement) }.ok()?;
    let rect = placement.rcNormalPosition;
    Some((
        i64::from(rect.right) - i64::from(rect.left),
        i64::from(rect.bottom) - i64::from(rect.top),
    ))
}

/// The DPI awareness the window was created with (`GetWindowDpiAwarenessContext`,
/// `GetAwarenessFromDpiAwarenessContext`), whatever the calling thread's. `None` for a window
/// that is gone or an awareness Windows does not name.
pub fn window_awareness(window: WindowId) -> Option<DpiAwareness> {
    // SAFETY: a query on a window handle; null for one that names no window.
    let context = unsafe { GetWindowDpiAwarenessContext(handle(window)) };
    if context.is_invalid() {
        return None;
    }
    // SAFETY: `context` is the valid context Windows returned above.
    match unsafe { GetAwarenessFromDpiAwarenessContext(context) } {
        DPI_AWARENESS_UNAWARE => Some(DpiAwareness::Unaware),
        DPI_AWARENESS_SYSTEM_AWARE => Some(DpiAwareness::SystemAware),
        DPI_AWARENESS_PER_MONITOR_AWARE => Some(DpiAwareness::PerMonitorAware),
        _ => None,
    }
}

/// The DPI the window is drawn for (`GetDpiForWindow`): 96 for a DPI-unaware window, the system
/// DPI of its process for a system-aware one, its monitor's for a per-monitor-aware one. `None`
/// for a window that is gone.
pub fn window_dpi(window: WindowId) -> Option<u32> {
    // SAFETY: a query on a window handle; 0 for one that names no window.
    let dpi = unsafe { GetDpiForWindow(handle(window)) };
    (dpi != 0).then_some(dpi)
}

/// The system DPI of the calling process: what a system-aware thread of this process scales by
/// (`GetDpiForSystem`, read under a system-aware thread context). `None` when Windows refuses
/// that context.
pub fn system_dpi() -> Option<u32> {
    in_context(&[DPI_AWARENESS_CONTEXT_SYSTEM_AWARE], |switched| {
        // SAFETY: the call takes no arguments.
        let dpi = switched.then(|| unsafe { GetDpiForSystem() })?;
        (dpi != 0).then_some(dpi)
    })
}

/// `IsZoomed`: the window is maximized.
pub fn is_maximized(window: WindowId) -> bool {
    // SAFETY: a query on a window handle; false for one that names no window.
    unsafe { IsZoomed(handle(window)) }.as_bool()
}

/// `IsHungAppWindow`: Windows considers the window's thread not responding (it has not
/// taken a message for about five seconds).
pub fn is_hung(window: WindowId) -> bool {
    // SAFETY: a query on a window handle; false for one that names no window.
    unsafe { IsHungAppWindow(handle(window)) }.as_bool()
}

/// The window's style (`GWL_STYLE`); 0 for a window that is gone.
pub fn style(window: WindowId) -> u32 {
    // SAFETY: reads one of the window's own values by a predefined index.
    unsafe { GetWindowLongW(handle(window), GWL_STYLE) as u32 }
}

/// The monitor a window is on, as [`monitor_of`] reads it.
#[derive(Debug, Clone, Copy)]
pub struct MonitorArea {
    /// The monitor's whole rectangle (`rcMonitor`), as `[left, top, right, bottom]` in physical
    /// desktop pixels.
    pub bounds: [i32; 4],
    /// The monitor's work area (`rcWork`: the monitor less the taskbar and docked app bars), as
    /// `[left, top, right, bottom]` in physical desktop pixels.
    pub work: [i32; 4],
    /// The monitor's effective DPI (`GetDpiForMonitor`, `MDT_EFFECTIVE_DPI`): 96 at 100 %
    /// scaling. `None` when Windows will not say.
    pub dpi: Option<u32>,
}

/// The monitor a window is on (`MonitorFromWindow`, the nearest one when it is on none; for a
/// minimized window, the one it was on before it was minimized), read under a per-monitor-aware
/// thread context. `None` when Windows has no monitor for it.
pub fn monitor_of(window: WindowId) -> Option<MonitorArea> {
    in_physical_pixels(|| {
        // SAFETY: a query on a window handle; with MONITOR_DEFAULTTONEAREST it returns a monitor
        // for any window, and null only for a handle that names none.
        let monitor = unsafe { MonitorFromWindow(handle(window), MONITOR_DEFAULTTONEAREST) };
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `monitor` is the handle returned above; `info` is a live MONITORINFO with its
        // size set, which the call fills.
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        // SAFETY: `monitor` is the handle returned above; `dpi_x` and `dpi_y` are live u32s the
        // call writes.
        let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
            .ok()
            .and_then(|()| (dpi_x != 0).then_some(dpi_x));
        let (work, whole) = (info.rcWork, info.rcMonitor);
        Some(MonitorArea {
            bounds: [whole.left, whole.top, whole.right, whole.bottom],
            work: [work.left, work.top, work.right, work.bottom],
            dpi,
        })
    })
}

/// `SetWindowPos` with `SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS` (and `SWP_NOSIZE`
/// when `keep_size`): moves and sizes the window to `rect`, given in physical desktop pixels.
/// For another thread's window the request is posted to that thread, so the caller never waits
/// for it.
///
/// `space` says in which coordinates the request is made (see [`RectSpace`]):
/// [`Physical`](RectSpace::Physical) under a per-monitor-aware thread context, as given;
/// [`Logical`](RectSpace::Logical) under a context of the window's own awareness, `rect`
/// converted with [`logical_rect`] from where the window is now in both spaces.
pub fn set_window_rect_async(
    window: WindowId,
    rect: TargetRect,
    space: RectSpace,
    keep_size: bool,
) -> Result<(), PlacementRefusal> {
    let mut flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    if keep_size {
        flags |= SWP_NOSIZE;
    }
    let edges = |r: TargetRect| [r.x, r.y, r.width, r.height];
    let (awareness, window_dpi, monitor_dpi) = match space {
        RectSpace::Physical
        | RectSpace::Logical {
            awareness: DpiAwareness::PerMonitorAware,
            ..
        } => return in_physical_pixels(|| set_window_pos(window, edges(rect), flags)),
        RectSpace::Logical {
            awareness,
            window_dpi,
            monitor_dpi,
        } => (awareness, window_dpi, monitor_dpi),
    };
    let context = match awareness {
        DpiAwareness::SystemAware => DPI_AWARENESS_CONTEXT_SYSTEM_AWARE,
        _ => DPI_AWARENESS_CONTEXT_UNAWARE,
    };
    let physical = window_rect(window).ok_or(PlacementRefusal::NoWindow)?;
    in_context(&[context], |switched| {
        if !switched {
            return Err(PlacementRefusal::ContextRefused);
        }
        let mut logical = RECT::default();
        // SAFETY: `logical` is a live RECT the call writes; it fails for a handle that names no
        // window.
        unsafe { GetWindowRect(handle(window), &mut logical) }
            .map_err(|_| PlacementRefusal::NoWindow)?;
        let converted = logical_rect(
            rect,
            (physical[0], physical[1]),
            (logical.left, logical.top),
            window_dpi,
            monitor_dpi,
        )
        .ok_or(PlacementRefusal::NoSafeCoordinates)?;
        set_window_pos(window, edges(converted), flags)
    })
}

fn set_window_pos(
    window: WindowId,
    rect: [i32; 4],
    flags: SET_WINDOW_POS_FLAGS,
) -> Result<(), PlacementRefusal> {
    // SAFETY: a request on a window handle with plain values; it fails for a handle that names
    // no window, or one Windows does not let this process move.
    unsafe {
        SetWindowPos(
            handle(window),
            None,
            rect[0],
            rect[1],
            rect[2],
            rect[3],
            flags,
        )
    }
    .map_err(|error| PlacementRefusal::Rejected(error.code().0))
}

/// The calling process's ID.
pub fn current_process_id() -> u32 {
    // SAFETY: the call takes no arguments.
    unsafe { GetCurrentProcessId() }
}

/// The integrity level of a process's token: the last sub-authority of its mandatory label's
/// SID (`SECURITY_MANDATORY_MEDIUM_RID` 0x2000 for a standard user's process, `_HIGH_RID`
/// 0x3000 for an elevated one). [`IntegrityRead::TokenDenied`] when Windows refuses the token
/// (which it does a standard user's process for an elevated one's).
fn token_integrity(process: HANDLE) -> IntegrityRead {
    let mut token = HANDLE::default();
    // SAFETY: `process` is a process handle the caller holds open (or the current process's
    // pseudo-handle); `token` is a live HANDLE the call writes, closed below.
    if let Err(error) = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } {
        return read_failure(&error, IntegrityRead::TokenDenied);
    }
    // A TOKEN_MANDATORY_LABEL and its SID: 16 bytes and at most 68. u64s for the alignment.
    let mut buffer = [0u64; 16];
    let mut written = 0u32;
    // SAFETY: `token` is open with TOKEN_QUERY; `buffer` is writable for the byte length
    // given, and `written` is a live u32 the call writes.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut written,
        )
    };
    let level = read.ok().and_then(|()| {
        // SAFETY: the call succeeded for TokenIntegrityLevel, so `buffer` starts with a
        // TOKEN_MANDATORY_LABEL (and is aligned for it), whose SID points into `buffer`.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid };
        if sid.is_invalid() {
            return None;
        }
        // SAFETY: `sid` is the valid SID Windows wrote into `buffer`, which is live.
        let count = unsafe { *GetSidSubAuthorityCount(sid) };
        let last = u32::from(count).checked_sub(1)?;
        // SAFETY: `last` is below the SID's sub-authority count, so the pointer is inside it.
        Some(unsafe { *GetSidSubAuthority(sid, last) })
    });
    // SAFETY: `token` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(token) };
    level.map_or(IntegrityRead::Failed, IntegrityRead::Level)
}

/// What a failed open means for reading an integrity level: `denied` for a refusal.
fn read_failure(error: &windows::core::Error, denied: IntegrityRead) -> IntegrityRead {
    if error.code() == ERROR_ACCESS_DENIED.to_hresult() {
        denied
    } else {
        IntegrityRead::Failed
    }
}

/// The integrity level of a process (see [`token_integrity`]). The process is opened with
/// `PROCESS_QUERY_LIMITED_INFORMATION`, which Windows grants across integrity levels; its token
/// with `TOKEN_QUERY`, which it usually does not grant a standard user's process for an elevated
/// one's ([`IntegrityRead::TokenDenied`]). A process whose own access rights are hardened (some
/// games' anti-cheat) refuses the open itself ([`IntegrityRead::ProcessDenied`]).
pub fn process_integrity(pid: u32) -> IntegrityRead {
    // SAFETY: opens a process by ID with query-only access; the handle is closed below.
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => process,
        Err(error) => return read_failure(&error, IntegrityRead::ProcessDenied),
    };
    let level = token_integrity(process);
    // SAFETY: `process` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(process) };
    level
}

/// The integrity level of the calling process.
pub fn own_integrity() -> Option<u32> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    match token_integrity(unsafe { GetCurrentProcess() }) {
        IntegrityRead::Level(level) => Some(level),
        _ => None,
    }
}

/// The window's extended style (`GWL_EXSTYLE`); 0 for a window that is gone.
pub fn ex_style(window: WindowId) -> u32 {
    // SAFETY: reads one of the window's own values by a predefined index.
    unsafe { GetWindowLongW(handle(window), GWL_EXSTYLE) as u32 }
}

/// The window's owner (`GW_OWNER`), if it has one.
pub fn owner(window: WindowId) -> Option<WindowId> {
    // SAFETY: a query on a window handle; an error (or null) when there is no owner.
    unsafe { GetWindow(handle(window), GW_OWNER) }
        .ok()
        .and_then(id)
}

/// The window has an owner window.
pub fn has_owner(window: WindowId) -> bool {
    owner(window).is_some()
}

/// The process of the packaged app shown inside a frame host's window: the process of the
/// frame's core window, when it is not the frame host itself.
pub fn hosted_app_process(frame: WindowId, frame_pid: u32) -> Option<u32> {
    let mut after = None;
    // A frame has a handful of children; the bound only keeps a misbehaving one from looping.
    for _ in 0..64 {
        // SAFETY: the class name is a NUL-terminated literal; the call searches the children of
        // `frame` after `after` and returns one, or an error when there are no more.
        let child = unsafe {
            FindWindowExW(
                Some(handle(frame)),
                after,
                w!("Windows.UI.Core.CoreWindow"),
                None,
            )
        }
        .ok()
        .filter(|child| !child.is_invalid())?;
        let pid = id(child).and_then(window_process);
        if let Some(pid) = pid.filter(|pid| *pid != frame_pid) {
            return Some(pid);
        }
        after = Some(child);
    }
    None
}

/// `EnumWindows`' callback: adds the window to the list `list` points to.
unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
    // SAFETY: `list` is the pointer `top_level_windows` passed to EnumWindows: a `Vec<WindowId>`
    // that outlives the enumeration and that nothing else touches while it runs.
    let list = unsafe { &mut *(list.0 as *mut Vec<WindowId>) };
    list.extend(id(window));
    true.into()
}

/// Every top-level window of the calling thread's desktop, front to back.
pub fn top_level_windows() -> Vec<WindowId> {
    let mut list: Vec<WindowId> = Vec::new();
    // SAFETY: `collect` matches the callback's signature and is called only during this call,
    // on this thread, with the pointer to `list` given here, which is live until it returns.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&raw mut list as isize)) };
    list
}

/// Posts a restore to a minimized or maximized window (`ShowWindowAsync`, so the caller never
/// waits for the window's thread). `SW_RESTORE` also activates the window. Whether Windows
/// started the operation (false for a window that is gone, or one it refuses to post to).
pub fn restore(window: WindowId) -> bool {
    // SAFETY: posts a show command to a window handle; nothing happens for one that names none.
    unsafe { ShowWindowAsync(handle(window), SW_RESTORE) }.as_bool()
}

/// The window's most recently active popup (`GetLastActivePopup`): a window it owns, or the
/// window itself when it was the last active, owns none, or is owned. `None` for a window that
/// is gone.
pub fn last_active_popup(window: WindowId) -> Option<WindowId> {
    // SAFETY: a query on a window handle; null for one that names no window.
    id(unsafe { GetLastActivePopup(handle(window)) })
}

/// `SetForegroundWindow`: whether Windows brought the window to the foreground.
pub fn set_foreground(window: WindowId) -> bool {
    // SAFETY: a request on a window handle; refused (false) when Windows does not allow the
    // calling process to change the foreground, or for a handle that names no window.
    unsafe { SetForegroundWindow(handle(window)) }.as_bool()
}

/// The name of a window station or desktop.
fn object_name(object: HANDLE) -> Option<String> {
    let mut buffer = [0u16; 256];
    // SAFETY: `object` is a window station or desktop handle the caller holds open; `buffer` is
    // writable for the byte length given, and UOI_NAME writes a NUL-terminated string into it.
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            None,
        )
    }
    .ok()?;
    Some(until_nul(&buffer))
}

/// The name of the process's window station ("WinSta0" for the interactive one).
pub fn station_name() -> Option<String> {
    // SAFETY: returns the process's own window station handle, which is not to be closed.
    let station = unsafe { GetProcessWindowStation() }.ok()?;
    object_name(HANDLE(station.0))
}

/// The name of the desktop the calling thread runs on.
pub fn thread_desktop_name() -> Option<String> {
    // SAFETY: GetCurrentThreadId takes no arguments; GetThreadDesktop returns the thread's own
    // desktop handle, which is not to be closed.
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    object_name(HANDLE(desktop.0))
}

/// The name of the desktop that has the input now; `None` when this process may not open it
/// (the secure desktop) or has no interactive window station.
pub fn input_desktop_name() -> Option<String> {
    // SAFETY: opens the input desktop with read access, not inheritable; closed below.
    let desktop =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }.ok()?;
    let name = object_name(HANDLE(desktop.0));
    // SAFETY: `desktop` was opened above and is closed exactly once.
    let _ = unsafe { CloseDesktop(desktop) };
    name
}

/// The process's own session, as the session manager reports it.
#[derive(Debug, Clone, Copy)]
pub struct SessionInfo {
    /// Connected to its console or remote display (`WTSActive`).
    pub connected: bool,
    /// Locked or unlocked; `None` when reported as unknown.
    pub locked: Option<bool>,
}

/// `WTSQuerySessionInformationW(WTSSessionInfoEx)` for the calling process's session.
pub fn session_info() -> Option<SessionInfo> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: `buffer` and `bytes` are live locals the call writes; on success `buffer` is
    // memory the call allocated, freed below.
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    }
    .ok()?;
    if buffer.is_null() {
        return None;
    }
    let info = (bytes as usize >= size_of::<WTSINFOEXW>()).then(|| {
        // SAFETY: the call succeeded for WTSSessionInfoEx, so `buffer` holds a WTSINFOEXW, and
        // it is at least that long. Read unaligned: the allocation's alignment is not promised.
        unsafe { buffer.0.cast::<WTSINFOEXW>().read_unaligned() }
    });
    // SAFETY: `buffer` was allocated by WTSQuerySessionInformationW and is freed exactly once.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    let info = info.filter(|info| info.Level == 1)?;
    // SAFETY: Level 1 says the union holds its WTSINFOEX_LEVEL1_W member, which is plain data.
    let level1 = unsafe { info.Data.WTSInfoExLevel1 };
    Some(SessionInfo {
        connected: level1.SessionState == WTSActive,
        locked: match level1.SessionFlags as u32 {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        },
    })
}

/// `RtlGetVersion`: the running system's major and minor version and build number, whatever
/// the executable's manifest declares.
pub fn os_version() -> Option<(u32, u32, u32)> {
    let mut info = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live OSVERSIONINFOW with its size set, which the call fills.
    let status = unsafe { RtlGetVersion(&mut info) };
    status
        .is_ok()
        .then_some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
}
