//! The state of the Windows desktop a stream host reports and acts on: the focused window's
//! keyboard layout, the foreground app, the windows a switcher would list, bringing one of them
//! to the foreground, where a window is on the desktop, placing a window (restore, move and
//! size, fit to a client's aspect), whether the desktop can take input now, and the Windows
//! version.
//!
//! Every function here is safe to call from any thread and injects nothing: none of them needs
//! the [`InputLease`](crate::InputLease). They are polls, and all but one return at once:
//! [`restore_window`] waits up to [`RESTORE_WAIT`] for the window to get there, so call it (and
//! the fitting sequence below) from a worker thread, never from a UI or stream thread. Nothing here registers for a
//! notification, because the notifications Windows offers for these need a window and a message
//! loop, which is the host's to own.
//!
//! The functions are built on Windows only. The types and the rules they apply (which windows a
//! switcher lists, how the session's state is told, how a layout is described) are portable and
//! tested on every platform.
//!
//! **A process with no interactive desktop** (a service, or a shell reached over SSH) has no
//! foreground window and sees no application windows: [`focused_layout`], [`focused_layout_id`]
//! and [`foreground_app`] return `None`, [`running_apps`] is empty, [`activate`] returns false,
//! [`window_bounds`] and [`window_layout`] find no window and [`session_state`] is
//! [`SessionState::Detached`].
//!
//! **Fitting a window to a client's screen.** [`window_layout`] reads where the window is and
//! the work area of its monitor; a maximized or minimized window is [`restore_window`]ed and
//! read again; [`WindowLayout::fit_to_aspect`] gives the outer rectangle that makes the visible
//! frame the largest rectangle of the client's aspect in the work area, centred; and, unless
//! [`WindowLayout::outer_is_near`] says it is there already, [`set_window_rect`] asks for it.
//! None of these touches the caller's own windows or an elevated app's (for a caller that is
//! not elevated), and none waits on a window that has stopped responding for longer than
//! [`RESTORE_WAIT`].
//!
//! **Not here.** App icons (a host that wants them reads them from the executable at
//! [`AppWindow::exe_path`]); change notifications; whether the display is off or asleep (see
//! [`SessionState`]).

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use streamcore_input::LayoutInfoMessage;

use crate::geometry::TargetRect;
use crate::keys;
use crate::layout::KeyLayout;

#[cfg(windows)]
use crate::win::sys;

/// A top-level window, as [`foreground_app`] and [`running_apps`] name it and [`activate`] takes
/// it.
///
/// Opaque: it can be compared, hashed and handed back, nothing else. It is valid on this computer
/// until the window closes, and means nothing in another run or on another computer. Windows may
/// reuse the value for a new window after the old one has closed, so a host should take a fresh
/// list rather than keep ids for long.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub(crate) isize);

impl WindowId {
    /// The window as the number a capture backend names a window by (the `window_id` of a
    /// window capture target, in `streamcore-video`'s `CaptureTarget::Window`), so a host can
    /// capture a window it found with [`running_apps`] or [`foreground_app`].
    ///
    /// It is the window's handle value, sign-extended to 64 bits, and is exactly as short-lived
    /// as the `WindowId`: it names the window on this computer, in this run of the desktop
    /// session, until the window closes. Never store it or send it to another computer as a
    /// name for the window.
    pub fn native_id(self) -> u64 {
        self.0 as i64 as u64
    }

    /// The window a native id names: the inverse of [`native_id`](Self::native_id), for an id
    /// that came from one (for example the `window_id` of a capture a host is running, to read
    /// that window's [`window_bounds`]). `None` for 0, which
    /// names no window, and for a value that is no window handle on this platform.
    ///
    /// Whether that window still exists is not checked here; every function that takes a
    /// `WindowId` finds nothing for one that is gone.
    pub fn from_native_id(id: u64) -> Option<Self> {
        let handle = isize::try_from(id as i64).ok()?;
        (handle != 0).then_some(Self(handle))
    }
}

impl fmt::Debug for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WindowId({:#x})", self.0)
    }
}

/// Which keyboard layout the focused window uses, for noticing a change: compare it with the
/// last one read. Opaque, and valid in this run only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutId(pub(crate) usize);

/// The app in the foreground.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForegroundApp {
    /// The process that owns the window; for a packaged (UWP) app, the app's own process rather
    /// than the frame host's when it can be told (see [`running_apps`]).
    pub pid: u32,
    /// The full path of the process's executable. `None` when Windows will not say (a protected
    /// process, or one that has just exited).
    pub exe_path: Option<PathBuf>,
    /// The window's title; empty when it has none.
    pub window_title: String,
    /// The foreground window itself. For a window with an owner (a dialog, or a legacy app's
    /// main window owned by its taskbar window) this is not the window [`running_apps`] lists:
    /// compare [`entry`](Self::entry) with [`AppWindow::window`], or this with
    /// [`AppWindow::content`].
    pub window: WindowId,
    /// The window [`running_apps`] lists for the foreground window: from it along its owners,
    /// the first that the list has (see [`listed_entry_of`]): the foreground window itself, a
    /// modal dialog's main window, a legacy app's taskbar window, or a legacy app's main window
    /// with a button of its own when a dialog of it is in front. `None` when neither the
    /// window nor any of its owners is listed (an unowned tool window, a window the shell
    /// draws, a window being shown or closed), so a host never looks for an entry the list
    /// does not have. The list itself is read at another moment, so a host compares it with a
    /// list taken at about the same time.
    pub entry: Option<WindowId>,
}

impl ForegroundApp {
    /// The executable's file name ("notepad.exe"), as Windows spells it.
    pub fn exe_name(&self) -> Option<String> {
        self.exe_path.as_deref().and_then(exe_name)
    }
}

/// One window a switcher would list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindow {
    pub window: WindowId,
    /// As [`ForegroundApp::pid`].
    pub pid: u32,
    /// As [`ForegroundApp::exe_path`].
    pub exe_path: Option<PathBuf>,
    /// The window's title, never empty.
    pub title: String,
    /// The window is minimized. [`activate`] restores it.
    pub minimized: bool,
    /// The window that shows the app: the one to capture, to read [`window_bounds`] and
    /// [`window_layout`] of, and to place. It is `window` itself, except for an app whose
    /// switcher entry is a window with no area of its own (see [`entry_content`]): then it is
    /// the window that entry owns and shows, and `window` stays the one to [`activate`] (as
    /// the taskbar does).
    ///
    /// It is read when the list is taken and is not updated: such an app may show itself in
    /// another window later (a minimized one hides its main window, and may bring back a
    /// different one), so call [`resolve_content`] with `window` again after [`activate`] or
    /// [`restore_window`], before streaming or placing it. For such an app
    /// [`ForegroundApp::window`] is usually this window and [`ForegroundApp::entry`] is
    /// `Some(window)`.
    ///
    /// It had an area when the list was taken; read its [`window_bounds`] for where it is now,
    /// which may be nowhere (see there).
    pub content: WindowId,
}

impl AppWindow {
    /// The executable's file name ("notepad.exe"), as Windows spells it.
    pub fn exe_name(&self) -> Option<String> {
        self.exe_path.as_deref().and_then(exe_name)
    }
}

/// The file name of a Windows path. Splits on both separators itself, so it reads a Windows path
/// the same way on every platform.
pub fn exe_name(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let name = text.rsplit(['\\', '/']).next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// The process that draws the frame of every packaged (UWP) app's window.
const FRAME_HOST: &str = "ApplicationFrameHost.exe";

/// Whether a window's process is the frame host of packaged apps, whose own process then has to
/// be looked up from the window inside the frame.
pub fn is_frame_host(exe_path: Option<&Path>) -> bool {
    exe_path
        .and_then(exe_name)
        .is_some_and(|name| name.eq_ignore_ascii_case(FRAME_HOST))
}

// ---------------------------------------------------------------------------------------------
// The switcher's list

/// `WS_EX_TOOLWINDOW`: a floating toolbar; never in the taskbar or the switcher.
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
/// `WS_EX_APPWINDOW`: forced onto the taskbar while visible.
pub const WS_EX_APPWINDOW: u32 = 0x0004_0000;
/// `WS_EX_NOACTIVATE`: the user cannot activate it, so it is not listed unless it asks to be.
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// What decides whether a top-level window is one a switcher lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WindowFacts {
    /// `IsWindowVisible`.
    pub visible: bool,
    /// DWM's `DWMWA_CLOAKED` is not zero: the window exists and counts as visible but is not
    /// shown (a window on another virtual desktop, a suspended packaged app, a shell surface).
    pub cloaked: bool,
    /// The window has a title.
    pub titled: bool,
    /// The window has an owner (`GW_OWNER`): a dialog or a palette of another window.
    pub owned: bool,
    /// The window is the shell's desktop: the window `GetShellWindow` names, or one of the
    /// shell's desktop classes (see [`is_shell_desktop_class`]).
    pub shell_desktop: bool,
    /// The extended window style (`GWL_EXSTYLE`).
    pub ex_style: u32,
}

/// Whether a window class is one the shell draws the desktop with: `Progman` (titled "Program
/// Manager") and `WorkerW`, the windows behind the icons and the wallpaper. They are visible,
/// titled, unowned top-level windows with no style that says they are not applications, so
/// only their class tells them apart.
pub fn is_shell_desktop_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("Progman") || class.eq_ignore_ascii_case("WorkerW")
}

/// Whether a switcher lists the window. The rule is the one Windows documents for taskbar
/// buttons, which Alt+Tab follows too, and of what is shown only what the user can see:
///
/// - the window is visible, not cloaked, and has a title;
/// - it is not the shell's desktop, whatever its styles say;
/// - `WS_EX_APPWINDOW` lists it whatever else is set;
/// - otherwise it is listed when it has no owner and is neither a tool window
///   (`WS_EX_TOOLWINDOW`) nor one the user cannot activate (`WS_EX_NOACTIVATE`).
///
/// An owned window (a modal dialog) is therefore not listed on its own: its owner is, and
/// activating the owner brings the dialog with it.
pub fn is_switcher_window(facts: &WindowFacts) -> bool {
    if !facts.visible || facts.cloaked || !facts.titled || facts.shell_desktop {
        return false;
    }
    if facts.ex_style & WS_EX_APPWINDOW != 0 {
        return true;
    }
    !facts.owned && facts.ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) == 0
}

/// A window that a listed window with no area owns, as [`entry_content`] weighs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedWindow {
    pub window: WindowId,
    /// Visible and not cloaked.
    pub shown: bool,
    /// A tool window (`WS_EX_TOOLWINDOW`): a palette, never the app's main window.
    pub tool: bool,
    /// Width times height of its outer rectangle (its restored rectangle when it is
    /// minimized), in whatever units it was read in (only compared with the other windows of
    /// the same entry, which share them); 0 for none.
    pub area: u64,
    /// It is listed as an entry in its own right ([`is_switcher_window`]: a shown, titled
    /// window with `WS_EX_APPWINDOW`), so it is never another entry's content.
    pub listed: bool,
}

/// Whether a window of this size has no area: either side zero or less. A legacy app's
/// taskbar window may be as wide as its form and 0 high, which is empty too.
pub fn is_empty_size(width: i64, height: i64) -> bool {
    width <= 0 || height <= 0
}

/// What to list for a window that passes [`is_switcher_window`] but has no area (or, minimized,
/// had none before: see [`running_apps`]): the window that shows the app
/// ([`AppWindow::content`]), or `None` to leave the entry out.
///
/// Some apps put their taskbar and Alt+Tab entry on a visible, titled, unowned window of zero
/// size and show themselves in windows that window owns: Delphi VCL apps built with
/// `MainFormOnTaskbar` off (the `TApplication` window), and some Lazarus/LCL apps. Their main
/// window is owned, so it is not listed itself, and the entry is the app's only one. Such an
/// entry is kept, and its content is the largest of the windows it owns that is shown, not a tool
/// window, not [`listed`](OwnedWindow::listed) itself and has an area (the front-most of
/// equals); a dialog it also owns is smaller than the main window. With no such window the entry
/// shows nothing that could be streamed or placed, and it is left out, whatever its styles: a
/// system host keeps such placeholders, some of them with `WS_EX_APPWINDOW`, and Alt+Tab does
/// not show them. A window it owns that is listed itself (one with `WS_EX_APPWINDOW`) is never
/// its content, so an app is not listed twice; if that leaves none, the entry is left out.
///
/// A `minimized` entry has hidden the windows it owns (a Delphi app hides its forms when it
/// minimizes), so for it a hidden window counts too. But such an app also owns forms it has
/// never shown (an options dialog, a splash screen) that may be larger than its main window, so
/// the window it last activated (`last_active`, from `GetLastActivePopup`) comes first when it
/// qualifies (not a tool window, not listed, with an area); only otherwise the largest.
/// `last_active` may be owned by the entry directly or through other windows (a dialog of the
/// main form, a form owned by a hidden one: Windows tracks the last active window of the whole
/// tree of windows an unowned window owns); the caller passes it only when its owners lead to
/// the entry ([`owned_through`]), weighed as `owned` is. Its content is then the window it will
/// show again, to stream and place once it is restored. `last_active` is not used for an entry
/// that is not minimized: the windows it shows are the ones it shows.
///
/// `owned` is front to back.
pub fn entry_content(
    owned: impl IntoIterator<Item = OwnedWindow>,
    minimized: bool,
    last_active: Option<OwnedWindow>,
) -> Option<WindowId> {
    let qualifies = |candidate: &OwnedWindow| {
        (candidate.shown || minimized)
            && !candidate.tool
            && !candidate.listed
            && candidate.area != 0
    };
    if minimized && let Some(last) = last_active.filter(qualifies) {
        return Some(last.window);
    }
    owned
        .into_iter()
        .filter(qualifies)
        .fold(None, |best: Option<OwnedWindow>, candidate| {
            if best.is_none_or(|b| candidate.area > b.area) {
                Some(candidate)
            } else {
                best
            }
        })
        .map(|content| content.window)
}

/// The window [`running_apps`] lists for `window` ([`ForegroundApp::entry`]): from `window`
/// along its owners (`GW_OWNER`, which `owner` reads), the first that `listed` says the list
/// has; `None` when none of them is.
///
/// [`listed_entry`] passes the test [`running_apps`] makes, so the two agree: the switcher rule
/// ([`is_switcher_window`]: visible, not cloaked, titled, not the shell's desktop, and either
/// `WS_EX_APPWINDOW` or unowned and neither a tool window nor one that cannot be activated), a
/// process behind the window, and for a window with no area, a window it shows
/// ([`entry_content`]). So a dialog maps to the main window it belongs to, a legacy app's main
/// window to its empty taskbar window, and a main window with a button of its own to itself;
/// and an unowned tool window, a cloaked window or a window whose owners are none of them
/// listed maps to `None` rather than to a window the list does not have.
///
/// At most [`MAX_OWNER_CHAIN`] owners are followed, so a chain Windows reports in a loop cannot
/// hold the caller; a longer one ends in `None`.
pub fn listed_entry_of(
    window: WindowId,
    mut listed: impl FnMut(WindowId) -> bool,
    owner: impl FnMut(WindowId) -> Option<WindowId>,
) -> Option<WindowId> {
    owner_chain(window, owner).find(|at| listed(*at))
}

/// Whether `window` is owned by `entry`, directly or through windows that `entry` owns:
/// following `window`'s owners (`GW_OWNER`, which `owner` reads), at most [`MAX_OWNER_CHAIN`]
/// of them, reaches `entry`. A window is not owned through itself. For the window a minimized
/// entry last activated (see [`entry_content`]).
pub fn owned_through(
    window: WindowId,
    entry: WindowId,
    owner: impl FnMut(WindowId) -> Option<WindowId>,
) -> bool {
    window != entry && owner_chain(window, owner).skip(1).any(|at| at == entry)
}

/// `window`, then its owner, that window's owner and so on: at most [`MAX_OWNER_CHAIN`] owners
/// after `window`.
fn owner_chain(
    window: WindowId,
    mut owner: impl FnMut(WindowId) -> Option<WindowId>,
) -> impl Iterator<Item = WindowId> {
    std::iter::successors(Some(window), move |at| owner(*at)).take(MAX_OWNER_CHAIN + 1)
}

/// How many owners [`listed_entry_of`] and [`owned_through`] follow at most.
pub const MAX_OWNER_CHAIN: usize = 32;

// ---------------------------------------------------------------------------------------------
// Where a window is

/// Where a window is on the desktop, in the desktop pixels a [`TargetRect`] uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBounds {
    /// The window as it is drawn: its frame (title bar and borders) and everything in it,
    /// without the invisible resize borders and the shadow around it. This is the rectangle a
    /// capture of the window shows, so it is the [`TargetRect`] for pointer input on a stream of
    /// that window: a point normalized to the picture lands on the same place in the window.
    pub frame: TargetRect,
    /// The client area (what the app draws below its title bar), cut to `frame`; the frame
    /// itself when Windows will not say. For a host that confines pointer input to the app's
    /// own content.
    pub client: TargetRect,
    /// The window is minimized. It is then drawn nowhere: `frame` and `client` are wherever
    /// Windows parks a minimized window (far off every screen) and must not be used as a
    /// target. [`activate`] restores the window.
    pub minimized: bool,
}

impl WindowBounds {
    /// Bounds from the two rectangles as Windows reports them, each as
    /// `[left, top, right, bottom]`; `client` is `None` when it could not be read.
    pub fn from_edges(frame: [i32; 4], client: Option<[i32; 4]>, minimized: bool) -> Self {
        let rect = |e: [i32; 4]| TargetRect::from_edges(e[0], e[1], e[2], e[3]);
        let frame = rect(frame);
        Self {
            frame,
            client: client.map_or(frame, |c| rect(c).clipped_to(&frame)),
            minimized,
        }
    }

    /// The rectangle to give the injector for a stream of this window: `frame`, when the window
    /// is shown and has any pixels.
    pub fn target(&self) -> Option<TargetRect> {
        (!self.minimized && self.frame.is_valid()).then_some(self.frame)
    }
}

// ---------------------------------------------------------------------------------------------
// Placing a window

/// `WS_THICKFRAME` (also `WS_SIZEBOX`): the window has a sizing border, so the user can resize
/// it.
pub const WS_THICKFRAME: u32 = 0x0004_0000;

/// How a window's app handles display scaling: the awareness the window was created with
/// (`GetWindowDpiAwarenessContext`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DpiAwareness {
    /// Drawn for 96 DPI and stretched by Windows on a scaled monitor. Windows shows the app
    /// coordinates scaled to 96 DPI (DPI virtualization).
    Unaware,
    /// Drawn for the system DPI (the scaling when the user signed in) and stretched by Windows
    /// on a monitor with another scaling; virtualized like an unaware one.
    SystemAware,
    /// Drawn for its monitor's DPI; its coordinates are physical pixels.
    PerMonitorAware,
}

/// The coordinates [`set_window_rect`] makes its request in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RectSpace {
    /// Physical desktop pixels, from a per-monitor-aware thread context.
    Physical,
    /// The window's own logical coordinates, from a thread context of the window's own
    /// awareness. The rectangle is converted with [`logical_rect`], anchored on where the window
    /// is now in both spaces and scaled by `window_dpi / monitor_dpi`.
    Logical {
        awareness: DpiAwareness,
        window_dpi: u32,
        monitor_dpi: u32,
    },
}

/// Which coordinates to move and size a window in ([`set_window_rect`]); `None` when none is
/// safe and the window is not moved.
///
/// The request is posted (`SWP_ASYNCWINDOWPOS`) and carried out on the window's own thread.
/// Windows does not document whether a posted request's coordinates are taken in the caller's
/// DPI context or in that thread's, and for a window that is not per-monitor aware the two
/// differ on a scaled monitor. So for such a window the request is made in a context of the
/// window's own awareness, with the rectangle converted to the window's logical coordinates: the
/// caller's context and the window's then agree, and either reading gives the same place.
///
/// - a window Windows does not stretch (`window_dpi == monitor_dpi`, as at 100 % for every
///   window), a per-monitor-aware window, or one whose awareness is unknown:
///   [`RectSpace::Physical`], as there is nothing to convert;
/// - a stretched unaware window: logical, in an unaware context (every unaware context scales
///   by 96);
/// - a stretched system-aware window: logical, in a system-aware context, when the window is
///   drawn for the caller's own system DPI (`window_dpi == own_system_dpi`), which is what a
///   system-aware context of the caller scales by. A process started before the user changed
///   the scaling keeps the old system DPI, and then the two differ: `None`;
/// - a window that is not per-monitor aware and whose DPI or monitor DPI is unknown: `None`.
pub fn rect_space(
    awareness: Option<DpiAwareness>,
    window_dpi: Option<u32>,
    monitor_dpi: Option<u32>,
    own_system_dpi: Option<u32>,
) -> Option<RectSpace> {
    if window_dpi.is_some() && window_dpi == monitor_dpi {
        return Some(RectSpace::Physical);
    }
    let awareness = match awareness {
        None | Some(DpiAwareness::PerMonitorAware) => return Some(RectSpace::Physical),
        Some(awareness) => awareness,
    };
    let (window_dpi, monitor_dpi) = (window_dpi?, monitor_dpi?);
    if awareness == DpiAwareness::SystemAware && own_system_dpi != Some(window_dpi) {
        return None;
    }
    Some(RectSpace::Logical {
        awareness,
        window_dpi,
        monitor_dpi,
    })
}

/// A rectangle in physical desktop pixels as a window's logical coordinates, for a window
/// Windows stretches by `monitor_dpi / window_dpi`: anchored on the window's outer rectangle's
/// origin as read in both spaces now (`physical_origin`, `logical_origin`), every edge's distance
/// from it scaled by `window_dpi / monitor_dpi` and rounded to the nearest pixel. The window
/// stays on its monitor (a fit is to the work area of the monitor it is on), where the mapping
/// is that one scale. `None` for a zero DPI, an empty result or one Windows could not take.
pub fn logical_rect(
    rect: TargetRect,
    physical_origin: (i32, i32),
    logical_origin: (i32, i32),
    window_dpi: u32,
    monitor_dpi: u32,
) -> Option<TargetRect> {
    if window_dpi == 0 || monitor_dpi == 0 {
        return None;
    }
    let (num, den) = (i64::from(window_dpi), i64::from(monitor_dpi));
    // Rounds half away from zero.
    let scale = |d: i64| {
        let scaled = d * num;
        (scaled + scaled.signum() * den / 2) / den
    };
    let edge = |origin: i32, logical: i32, at: i64| {
        i32::try_from(i64::from(logical) + scale(at - i64::from(origin))).ok()
    };
    let (x, y) = (i64::from(rect.x), i64::from(rect.y));
    let left = edge(physical_origin.0, logical_origin.0, x)?;
    let top = edge(physical_origin.1, logical_origin.1, y)?;
    let right = edge(
        physical_origin.0,
        logical_origin.0,
        x + i64::from(rect.width),
    )?;
    let bottom = edge(
        physical_origin.1,
        logical_origin.1,
        y + i64::from(rect.height),
    )?;
    let converted = TargetRect::from_edges(left, top, right, bottom);
    converted.is_valid().then_some(converted)
}

/// Why [`try_set_window_rect`] did not ask Windows to place a window, or why Windows refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementRefusal {
    /// The rectangle is empty.
    EmptyRect,
    /// The window has closed (or its layout could not be read).
    NoWindow,
    /// The window belongs to the calling process.
    OwnProcess,
    /// [`WindowLayout::higher_integrity`].
    HigherIntegrity,
    /// The window is maximized: [`restore_window`] first.
    Maximized,
    /// The window is minimized: [`restore_window`] first.
    Minimized,
    /// The rectangle would change the size of a window that is not resizable.
    NotResizable,
    /// [`rect_space`] found no safe coordinates for this window.
    NoSafeCoordinates,
    /// The window is placed in logical coordinates (Windows stretches it) and the rectangle
    /// would take it off the monitor it is on ([`WindowLayout::stays_on_monitor`]): the
    /// conversion is right on that monitor only.
    OtherMonitor,
    /// Windows refused the thread DPI context the request is made in.
    ContextRefused,
    /// `SetWindowPos` failed, with this `HRESULT`.
    Rejected(i32),
}

/// Where a window is and the room it has, for a host that moves or sizes it (for example to fit
/// it to a client's screen). Every rectangle is in physical desktop pixels, the pixels a
/// [`TargetRect`] uses, whatever the calling process's DPI awareness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowLayout {
    /// The window's outer rectangle (`GetWindowRect`): its frame plus the invisible resize
    /// borders Windows keeps around it (on Windows 10 and 11, a few pixels left, right and
    /// below). This is the rectangle [`set_window_rect`] takes.
    pub outer: TargetRect,
    /// The window as it is drawn (`DWMWA_EXTENDED_FRAME_BOUNDS`): its title bar, borders and
    /// content, without the invisible borders and the shadow. What the user sees, and what a
    /// capture of the window shows. `outer` when the compositor will not say.
    pub frame: TargetRect,
    /// The work area of the monitor the window is on (`MonitorFromWindow`, the nearest monitor
    /// when it is on none; `GetMonitorInfoW`'s `rcWork`): the monitor less the taskbar and any
    /// docked app bars. For a minimized window, the monitor it was on before.
    pub work_area: TargetRect,
    /// The whole of that monitor (`rcMonitor`).
    pub monitor: TargetRect,
    /// That monitor's effective DPI (`GetDpiForMonitor`): 96 at 100 % scaling, 144 at 150 %.
    /// `None` when Windows will not say.
    pub monitor_dpi: Option<u32>,
    /// How the window's app handles scaling. `None` when Windows will not say.
    pub dpi_awareness: Option<DpiAwareness>,
    /// The DPI the window is drawn for (`GetDpiForWindow`): 96 for an unaware window, the
    /// system DPI of its process for a system-aware one, `monitor_dpi` for a per-monitor-aware
    /// one. Windows stretches the window by `monitor_dpi / window_dpi`. `None` when Windows
    /// will not say.
    pub window_dpi: Option<u32>,
    /// The window is maximized (`IsZoomed`). Its `outer` then reaches past the work area by the
    /// invisible borders, and Windows puts it back there on its own, so [`set_window_rect`]
    /// refuses it: [`restore_window`] first.
    pub maximized: bool,
    /// The window is minimized (`IsIconic`). `outer` and `frame` are then wherever Windows
    /// parks a minimized window, far off every screen; [`restore_window`] first.
    pub minimized: bool,
    /// The window has a sizing border (`WS_THICKFRAME`). One without it (a fixed-size dialog,
    /// many games) is one its app does not expect to be resized: [`set_window_rect`] moves it
    /// but refuses a new size.
    pub resizable: bool,
    /// The window belongs to the calling process. [`restore_window`] and [`set_window_rect`]
    /// leave such windows alone; a host places its own windows itself.
    pub own_process: bool,
    /// The window's process runs at a higher integrity level than the caller: an elevated app,
    /// for a caller that is not. Windows refuses to move, size or restore such a window for the
    /// caller, so [`restore_window`] and [`set_window_rect`] return false without trying.
    ///
    /// Windows usually will not let a caller below high integrity read an elevated process's
    /// level at all (it opens the process but refuses its token), so a refused token is taken
    /// as a higher level for such a caller (see [`outranks_caller`]).
    ///
    /// A process that refuses to be opened at all ([`IntegrityRead::ProcessDenied`]) is not
    /// taken as higher, nor one whose level cannot be read for another reason; the request is
    /// then made and Windows decides. That covers hardened access rights (some games'
    /// anti-cheat), and also an app elevated with another user's credentials (an administrator's
    /// typed at the consent prompt): its process belongs to that user, whose access rules
    /// refuse the caller the process itself, so it is not flagged although it runs at high
    /// integrity. Whether Windows then fails [`set_window_rect`]'s posted request (reported as
    /// [`PlacementRefusal::Rejected`]) or accepts it and does nothing is not known; for
    /// [`restore_window`] see there. [`window_integrity`] says which case a window is.
    pub higher_integrity: bool,
}

impl WindowLayout {
    /// Whether [`restore_window`] and [`set_window_rect`] would act on this window at all: it
    /// is neither the caller's own nor one Windows will not let the caller change.
    pub fn placeable(&self) -> bool {
        !self.own_process && !self.higher_integrity
    }

    /// The outer rectangle that makes the window's visible frame the largest rectangle of the
    /// aspect `aspect_w`:`aspect_h` that fits in the work area, centred in it: the rectangle a
    /// host passes to [`set_window_rect`] to fit the window to a client's screen.
    ///
    /// The frame is what is fitted, not the outer rectangle: the invisible borders, measured
    /// side by side as the difference between `outer` and `frame`, are added back around it, so
    /// they may reach past the work area as they do for a maximized window. Sizes are rounded
    /// down, so the frame never leaves the work area and its aspect is right to within a pixel.
    /// The app may still refuse the size (a minimum or maximum size of its own, or a size it
    /// rounds to its content); read the layout again to see what it took.
    ///
    /// `None` when there is nothing to fit or no way to tell what to: an aspect with a zero
    /// side, a window that is maximized or minimized (the borders are then not the ones it
    /// will have: restore it, read the layout again, then fit), one that is not
    /// [`resizable`](Self::resizable), or an empty frame or work area.
    pub fn fit_to_aspect(&self, aspect_w: u32, aspect_h: u32) -> Option<TargetRect> {
        if aspect_w == 0
            || aspect_h == 0
            || self.maximized
            || self.minimized
            || !self.resizable
            || !self.frame.is_valid()
            || !self.outer.is_valid()
            || !self.work_area.is_valid()
        {
            return None;
        }
        let (aw, ah) = (i64::from(aspect_w), i64::from(aspect_h));
        let (ww, wh) = (
            i64::from(self.work_area.width),
            i64::from(self.work_area.height),
        );
        // The largest w x h with w:h = aw:ah inside ww x wh, rounded down.
        let (w, h) = if ww * ah <= wh * aw {
            (ww, ww * ah / aw)
        } else {
            (wh * aw / ah, wh)
        };
        let (w, h) = (w.max(1), h.max(1));
        let x = i64::from(self.work_area.x) + (ww - w) / 2;
        let y = i64::from(self.work_area.y) + (wh - h) / 2;
        let [left, top, right, bottom] = self.invisible_borders();
        // Every edge must be a coordinate Windows can take.
        let int = |v: i64| i32::try_from(v).ok();
        let (out_x, out_y) = (x - left, y - top);
        let (out_w, out_h) = (w + left + right, h + top + bottom);
        int(out_x + out_w)?;
        int(out_y + out_h)?;
        Some(TargetRect::new(
            int(out_x)?,
            int(out_y)?,
            int(out_w)?,
            int(out_h)?,
        ))
    }

    /// The invisible borders on each side, `[left, top, right, bottom]`: the difference between
    /// `outer` and `frame`. A frame reported past the outer rectangle (which Windows does not
    /// do) counts as none.
    fn invisible_borders(&self) -> [i64; 4] {
        let [ol, ot, or, ob] = edges(&self.outer);
        let [fl, ft, fr, fb] = edges(&self.frame);
        [
            (fl - ol).max(0),
            (ft - ot).max(0),
            (or - fr).max(0),
            (ob - fb).max(0),
        ]
    }

    /// Whether an outer rectangle for this window keeps it on the monitor it is on now: the
    /// rectangle less the window's invisible borders lies inside [`monitor`](Self::monitor).
    /// [`set_window_rect`] refuses any other for a window it places in logical coordinates.
    pub fn stays_on_monitor(&self, rect: &TargetRect) -> bool {
        let [bl, bt, br, bb] = self.invisible_borders();
        let [l, t, r, b] = edges(rect);
        let [ml, mt, mr, mb] = edges(&self.monitor);
        l + bl >= ml
            && t + bt >= mt
            && r - br <= mr
            && b - bb <= mb
            && l + bl < r - br
            && t + bt < b - bb
    }

    /// Whether the outer rectangle is already `rect` to within `tolerance` pixels on every edge.
    /// A host that fits a window each time a client reports its screen checks this first and
    /// leaves a window that is already fitted alone, so nothing nudges it back and forth by a
    /// rounding pixel. 2 is a good tolerance.
    pub fn outer_is_near(&self, rect: &TargetRect, tolerance: u32) -> bool {
        edges(&self.outer)
            .into_iter()
            .zip(edges(rect))
            .all(|(a, b)| (a - b).abs() <= i64::from(tolerance))
    }
}

/// `SECURITY_MANDATORY_HIGH_RID`: the integrity level of an elevated process.
pub const HIGH_INTEGRITY: u32 = 0x3000;

/// What reading the integrity level of a window's process gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityRead {
    /// The level: the last sub-authority of the token's mandatory label (0x2000 for a standard
    /// user's process, [`HIGH_INTEGRITY`] for an elevated one).
    Level(u32),
    /// Windows refused the process's token (`ERROR_ACCESS_DENIED` from `OpenProcessToken`)
    /// after opening the process: what a caller below high integrity gets for an elevated
    /// process.
    TokenDenied,
    /// Windows refused to open the process at all (`ERROR_ACCESS_DENIED` from `OpenProcess`
    /// with `PROCESS_QUERY_LIMITED_INFORMATION`, which it grants across integrity levels): a
    /// process with hardened access rights, such as a game whose anti-cheat strips them. Says
    /// nothing about its integrity level.
    ProcessDenied,
    /// It could not be read for another reason (the process has exited).
    Failed,
}

/// A rectangle's edges, `[left, top, right, bottom]`, wide enough for any sum.
fn edges(r: &TargetRect) -> [i64; 4] {
    [
        i64::from(r.x),
        i64::from(r.y),
        i64::from(r.x) + i64::from(r.width),
        i64::from(r.y) + i64::from(r.height),
    ]
}

/// Whether Windows' integrity rule keeps the caller from changing a window
/// ([`WindowLayout::higher_integrity`]), from what reading the window's process gave and the
/// caller's own level:
///
/// - a level read: when it is above the caller's;
/// - the token refused ([`IntegrityRead::TokenDenied`]): when the caller is below
///   [`HIGH_INTEGRITY`] (not elevated), because that is how Windows answers such a caller for
///   an elevated process. An elevated caller is refused only by processes it may change anyway,
///   or by protected ones, so a refusal says nothing then;
/// - the process refused ([`IntegrityRead::ProcessDenied`]), anything else, or the caller's own
///   level unknown: false. The request is made, and if Windows refuses it that comes back from
///   [`try_set_window_rect`] as [`PlacementRefusal::Rejected`].
pub fn outranks_caller(window: IntegrityRead, own_level: Option<u32>) -> bool {
    match (window, own_level) {
        (IntegrityRead::Level(window), Some(own)) => window > own,
        (IntegrityRead::TokenDenied, Some(own)) => own < HIGH_INTEGRITY,
        _ => false,
    }
}

/// How long [`restore_window`] waits for a window to leave its maximized or minimized state.
pub const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

// ---------------------------------------------------------------------------------------------
// The session

/// Whether the interactive desktop can take input now.
///
/// **What this cannot tell.** Whether the display is off or the computer is about to sleep:
/// Windows reports that only as power notifications to a window or a service, which a poll cannot
/// read. Which secure desktop has the input (a consent prompt, the sign-in screen or
/// Ctrl+Alt+Del all look the same from a user's process). And a lock that Windows has not
/// reported yet: the flag is set a moment after the lock screen appears, and in that moment the
/// answer is [`SecureDesktop`](Self::SecureDesktop).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SessionState {
    /// The desktop this process runs on has the input: injected input reaches its windows.
    Ready,
    /// The workstation is locked. Decided from the session's lock flag before any desktop is
    /// compared, so it is the answer whichever desktop has the input while locked.
    Locked,
    /// Another desktop has the input and the session is not reported as locked: a consent (UAC)
    /// prompt on the secure desktop, the sign-in screen, Ctrl+Alt+Del or a screen saver that
    /// asks for the password. Input injected now reaches nothing.
    SecureDesktop,
    /// This process's session has no interactive desktop in front of anyone: it runs in a
    /// service's session or on a window station of its own (a shell reached over SSH), or its
    /// remote-desktop or console session is disconnected.
    Detached,
}

/// What [`session_state`] reads, for [`classify_session`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionFacts {
    /// The process's window station is the interactive one (`WinSta0`).
    pub interactive_station: bool,
    /// The session is connected to its console or remote display; `None` when Windows will not
    /// say.
    pub connected: Option<bool>,
    /// The session is locked; `None` when Windows reports the lock state as unknown.
    pub locked: Option<bool>,
    /// The name of the desktop that has the input; `None` when this process may not open it,
    /// which is the case for the secure desktop.
    pub input_desktop: Option<String>,
    /// The name of the desktop the calling thread runs on.
    pub own_desktop: Option<String>,
}

/// The name of the desktop applications run on.
const APPLICATION_DESKTOP: &str = "Default";

/// Tells the session's state from what was read. In order: no interactive window station or a
/// disconnected session is [`Detached`](SessionState::Detached); a reported lock is
/// [`Locked`](SessionState::Locked); the input on this thread's own desktop is
/// [`Ready`](SessionState::Ready); anything else is
/// [`SecureDesktop`](SessionState::SecureDesktop).
pub fn classify_session(facts: &SessionFacts) -> SessionState {
    if !facts.interactive_station || facts.connected == Some(false) {
        return SessionState::Detached;
    }
    if facts.locked == Some(true) {
        return SessionState::Locked;
    }
    let own = facts.own_desktop.as_deref().unwrap_or(APPLICATION_DESKTOP);
    match facts.input_desktop.as_deref() {
        Some(input) if input.eq_ignore_ascii_case(own) => SessionState::Ready,
        _ => SessionState::SecureDesktop,
    }
}

// ---------------------------------------------------------------------------------------------
// The keyboard layout

/// The arrangement of the letters, told from the top letter row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutFamily {
    Qwerty,
    Azerty,
    Qwertz,
    Dvorak,
    Colemak,
}

impl LayoutFamily {
    /// The name a layout description carries: "QWERTY", "AZERTY", "QWERTZ", "Dvorak", "Colemak".
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Qwerty => "QWERTY",
            Self::Azerty => "AZERTY",
            Self::Qwertz => "QWERTZ",
            Self::Dvorak => "Dvorak",
            Self::Colemak => "Colemak",
        }
    }
}

/// The six keys that spell QWERTY on a US keyboard, as HID usages.
const FAMILY_KEYS: [u16; 6] = [0x14, 0x1A, 0x08, 0x15, 0x17, 0x1C];

/// The family of a layout from its labels (as [`layout_info`] builds them): what the six keys
/// that spell QWERTY on a US keyboard type unshifted. `None` for any other arrangement,
/// including layouts in other scripts.
pub fn layout_family(labels: &HashMap<String, Vec<String>>) -> Option<LayoutFamily> {
    let mut row = String::new();
    for hid in FAMILY_KEYS {
        row.push_str(&labels.get(&hid.to_string())?.first()?.to_lowercase());
    }
    match row.as_str() {
        "qwerty" => Some(LayoutFamily::Qwerty),
        "azerty" => Some(LayoutFamily::Azerty),
        "qwertz" => Some(LayoutFamily::Qwertz),
        "',.pyf" => Some(LayoutFamily::Dvorak),
        "qwfpgj" => Some(LayoutFamily::Colemak),
        _ => None,
    }
}

/// The keys a layout description labels, as HID usages: the letters, the digits, the punctuation
/// keys of the main block, and the two keys only ISO keyboards have (0x32 beside Return, 0x64
/// beside the left Shift).
///
/// 0x31 (the US backslash key) and 0x32 (the ISO key beside Return) are one key to Windows: both
/// send scan code 0x2B, and a keyboard has one or the other. Both are listed and always carry
/// the same label, so a client can draw whichever its keyboard shape has.
pub fn labelled_keys() -> impl Iterator<Item = u16> {
    (0x04..=0x27).chain(0x2D..=0x38).chain([0x64])
}

/// What a key shows: the character it types, or for a dead key the accent it starts.
fn label(layout: &dyn KeyLayout, vk: u16, scan: u16, shift: bool) -> Option<String> {
    layout
        .translate(vk, scan, shift, false)
        .or_else(|| layout.dead_key(vk, scan, shift))
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// Describes a layout for a client that draws its keys: each of [`labelled_keys`] that the
/// layout has, by HID usage (as a decimal string), with what it types unshifted and with Shift.
/// A key with no character for one of the two has an empty string there; a key with neither is
/// left out. Keys are read by physical position, so the labels are right for layouts that move
/// letters. A dead key is labelled with its accent.
///
/// `id` is the layout's identifier (its KLID on Windows) and `locale` its language tag. The name
/// is the layout's own ([`KeyLayout::name`]).
pub fn layout_info(layout: &dyn KeyLayout, id: &str, locale: Option<String>) -> LayoutInfoMessage {
    let mut labels = HashMap::new();
    for hid in labelled_keys() {
        let scan = keys::hid_to_scan(hid);
        let vk = layout.vk_from_scan(scan);
        if scan == 0 || vk == 0 {
            continue;
        }
        let plain = label(layout, vk, scan, false);
        let shifted = label(layout, vk, scan, true);
        if plain.is_none() && shifted.is_none() {
            continue;
        }
        labels.insert(
            hid.to_string(),
            vec![plain.unwrap_or_default(), shifted.unwrap_or_default()],
        );
    }
    LayoutInfoMessage {
        id: id.to_owned(),
        name: layout.name(),
        short: layout_family(&labels).map(|family| family.as_str().to_owned()),
        locale,
        labels,
    }
}

// ---------------------------------------------------------------------------------------------
// The Windows version

/// A Windows version as text: "10.0.26200".
pub fn format_version(major: u32, minor: u32, build: u32) -> String {
    format!("{major}.{minor}.{build}")
}

// ---------------------------------------------------------------------------------------------
// The functions (Windows only)

/// The keyboard layout the foreground window's keys are resolved on, described for a client:
/// its identifier (the KLID, "0000040C"), its name as Windows shows it, its language tag
/// ("fr-FR"), its family and its key labels (see [`layout_info`]).
///
/// It is the layout the [`Injector`](crate::Injector) resolves shortcuts and text on, found the
/// same way. Windows keeps a layout per thread, and the thread asked is: the one that owns the
/// focused window, as the foreground window's thread reports it; else the foreground window's
/// own thread; else, when neither will say (some console windows), the calling thread.
///
/// **Packaged (UWP) apps are a known gap.** Their foreground window belongs to a shared frame
/// host, whose thread usually reports no focused window, while the keys go to the app's own
/// window on another thread in another process. So for these apps this is the frame host
/// thread's layout. That is the app's layout when Windows keeps one layout for all windows (the
/// default), and may not be when "let me use a different input method for each app window" is
/// on. The injector has the same gap, so the two still agree with each other.
///
/// `None` when no window is in the foreground. It reads the registry and asks the layout about
/// every labelled key, so poll [`focused_layout_id`] and call this when that changes.
///
/// The labels are read with `ToUnicodeEx` and its flag that leaves the keyboard state alone,
/// which Windows 10 1607 and later honour. An older Windows ignores the flag, and asking about
/// a dead key there would leave it pending for the next key typed; the synthetic pointer
/// devices this crate is built on need a later Windows than that anyway.
#[cfg(windows)]
pub fn focused_layout() -> Option<LayoutInfoMessage> {
    let layout = sys::layout::focused_window_layout()?;
    Some(layout_info(&layout, &layout.klid(), layout.language_tag()))
}

/// Which layout [`focused_layout`] would describe now. Cheap (three calls, no registry), for a
/// host that polls to notice the user switching layouts or moving to a window with another one.
/// `None` when no window is in the foreground.
#[cfg(windows)]
pub fn focused_layout_id() -> Option<LayoutId> {
    sys::layout::focused_window_layout().map(|layout| LayoutId(layout.handle()))
}

/// The process behind a window, looking inside the frame of a packaged app.
#[cfg(windows)]
fn window_process(window: WindowId) -> Option<(u32, Option<PathBuf>)> {
    let pid = sys::desktop::window_process(window)?;
    let exe_path = sys::desktop::process_image(pid);
    if is_frame_host(exe_path.as_deref())
        && let Some(app) = sys::desktop::hosted_app_process(window, pid)
    {
        return Some((app, sys::desktop::process_image(app)));
    }
    Some((pid, exe_path))
}

/// The app whose window is in the foreground: its process, executable, window title and window.
///
/// `None` when no window is in the foreground, which happens for a moment whenever the foreground
/// changes, and for as long as the workstation is locked or a secure desktop has the input.
///
/// The title is read without sending the window a message (`InternalGetWindowText`), so a window
/// that has stopped responding cannot stall the call. [`ForegroundApp::entry`] is found as
/// [`listed_entry`] finds it, with the same tests as [`running_apps`] (none of which sends a
/// message either); for an app whose entry has no area that includes reading the top-level
/// windows.
#[cfg(windows)]
pub fn foreground_app() -> Option<ForegroundApp> {
    let window = sys::desktop::foreground_window()?;
    let (pid, exe_path) = window_process(window)?;
    let entry = listed_entry(window);
    Some(ForegroundApp {
        pid,
        exe_path,
        window_title: sys::desktop::window_title(window),
        window,
        entry,
    })
}

/// The window [`running_apps`] lists for `window` (see [`listed_entry_of`]): for matching a
/// window that is not listed itself, such as a dialog, with its entry. Each window along the
/// owners is tested as [`running_apps`] tests it, read now. `None` for a window that has closed,
/// and for one whose owners are none of them listed.
#[cfg(windows)]
pub fn listed_entry(window: WindowId) -> Option<WindowId> {
    let shell = sys::desktop::shell_window();
    listed_entry_of(
        window,
        |at| listing(at, None, shell).is_some(),
        sys::desktop::owner,
    )
}

/// The application windows a switcher would list, front to back (Windows' own Z order): the
/// visible top-level windows that are not cloaked, have a title and pass the taskbar rule (see
/// [`is_switcher_window`]).
///
/// What that leaves out: the shell's own desktop window ("Program Manager"), windows on other
/// virtual desktops and suspended packaged apps (both are cloaked), tool windows, owned dialogs
/// (their owner is listed), windows with no title, a window with no area (or, minimized, none
/// before it was minimized) that shows nothing through a window it owns (a system host's
/// placeholder, which Alt+Tab does not show either; see [`entry_content`] for the apps whose
/// entry is such a window and is kept; a window it owns that is listed itself is never its
/// content), and every window of another session or desktop. The caller's own
/// windows are listed like any other; filter by [`AppWindow::pid`] to leave them out.
///
/// Stream, place and read the bounds of [`AppWindow::content`]; activate
/// [`AppWindow::window`]. The two differ only for an entry with no area, and for those the
/// content is as of this call: [`resolve_content`] again after activating or restoring one.
///
/// A packaged (UWP) app's window belongs to a shared frame host process. For those the app's own
/// process is looked up from the window inside the frame, so `pid` and `exe_path` name the app.
/// A packaged app that is minimized keeps its own window elsewhere, and then the frame host is
/// what is reported.
///
/// Icons are not read here.
///
/// **A snapshot.** Each window is tested once, as the list is taken, and the area test is on
/// the outer rectangle (`GetWindowRect`), not on the frame DWM draws. So a listed window's
/// content can have no area by the time a host reads its [`window_bounds`]: a window being
/// shown, closed or laid out (a system prompt such as "Windows Security" has been listed and
/// then read with an empty frame and client area). The list keeps such a window, since it is
/// one the user can switch to; its bounds then have no [`target`](WindowBounds::target), and a
/// host waits for one before it streams the window or maps input onto it.
#[cfg(windows)]
pub fn running_apps() -> Vec<AppWindow> {
    let shell = sys::desktop::shell_window();
    let windows = sys::desktop::top_level_windows();
    windows
        .iter()
        .copied()
        .filter_map(|window| {
            let Listing {
                title,
                minimized,
                content,
            } = listing(window, Some(&windows), shell)?;
            let (pid, exe_path) = window_process(window)?;
            Some(AppWindow {
                window,
                pid,
                exe_path,
                title,
                minimized,
                content,
            })
        })
        .collect()
}

/// What [`running_apps`] lists a window with.
#[cfg(windows)]
struct Listing {
    title: String,
    minimized: bool,
    content: WindowId,
}

/// Whether [`running_apps`] lists `window`, and with what: it passes the switcher rule, has a
/// process, and shows something ([`content_of`]). `windows` is the top-level windows, when they
/// have been read already; they are read here only for an entry with no area.
#[cfg(windows)]
fn listing(
    window: WindowId,
    windows: Option<&[WindowId]>,
    shell: Option<WindowId>,
) -> Option<Listing> {
    let title = sys::desktop::window_title(window);
    if !is_switcher_window(&switcher_facts(window, &title, shell)) {
        return None;
    }
    sys::desktop::window_process(window)?;
    let minimized = sys::desktop::is_minimized(window);
    let content = content_of(window, minimized, windows, shell)?;
    Some(Listing {
        title,
        minimized,
        content,
    })
}

/// What [`is_switcher_window`] decides on, read for a window whose title is `title`.
#[cfg(windows)]
fn switcher_facts(window: WindowId, title: &str, shell: Option<WindowId>) -> WindowFacts {
    WindowFacts {
        visible: sys::desktop::is_visible(window),
        cloaked: sys::desktop::is_cloaked(window),
        titled: !title.is_empty(),
        owned: sys::desktop::has_owner(window),
        shell_desktop: shell == Some(window)
            || is_shell_desktop_class(&sys::desktop::class_name(window)),
        ex_style: sys::desktop::ex_style(window),
    }
}

/// The window that shows the app whose switcher entry is `entry` ([`AppWindow::content`]), read
/// now: for a host that took [`running_apps`] earlier and has since activated or restored the
/// entry. `entry` itself for an ordinary window; for an entry with no area, the window it owns
/// and shows (see [`entry_content`]). `None` for a window that has closed, and for an empty
/// entry that shows nothing.
#[cfg(windows)]
pub fn resolve_content(entry: WindowId) -> Option<WindowId> {
    if !sys::desktop::is_window(entry) {
        return None;
    }
    content_of(
        entry,
        sys::desktop::is_minimized(entry),
        None,
        sys::desktop::shell_window(),
    )
}

/// [`resolve_content`] with the window's state already read, and the top-level windows when
/// they have been (otherwise they are read here, only for an entry with no area).
///
/// An entry is empty when its outer rectangle is, or, minimized, when its normal (restored)
/// rectangle is: a minimized window's own rectangle is the small one Windows parks it in. Both
/// are plain reads with no change of DPI context, because a size that is zero is zero in every
/// DPI's units, and they come after every other test `running_apps` makes.
///
/// A minimized entry's last active window counts when the entry owns it directly or through
/// other windows ([`owned_through`]).
#[cfg(windows)]
fn content_of(
    window: WindowId,
    minimized: bool,
    windows: Option<&[WindowId]>,
    shell: Option<WindowId>,
) -> Option<WindowId> {
    if !sys_size(window, minimized).is_some_and(|(w, h)| is_empty_size(w, h)) {
        return Some(window);
    }
    let last_active = if minimized {
        sys::desktop::last_active_popup(window)
            .filter(|popup| owned_through(*popup, window, sys::desktop::owner))
            .map(|popup| weigh(popup, shell))
    } else {
        None
    };
    let read;
    let windows = match windows {
        Some(windows) => windows,
        None => {
            read = sys::desktop::top_level_windows();
            &read
        }
    };
    entry_content(owned_by(window, windows, shell), minimized, last_active)
}

/// The top-level windows `owner` owns, front to back, as [`entry_content`] weighs them.
#[cfg(windows)]
fn owned_by(owner: WindowId, windows: &[WindowId], shell: Option<WindowId>) -> Vec<OwnedWindow> {
    windows
        .iter()
        .filter(|w| sys::desktop::owner(**w) == Some(owner))
        .map(|&window| weigh(window, shell))
        .collect()
}

/// A window an entry owns, as [`entry_content`] weighs it.
#[cfg(windows)]
fn weigh(window: WindowId, shell: Option<WindowId>) -> OwnedWindow {
    let title = sys::desktop::window_title(window);
    let facts = switcher_facts(window, &title, shell);
    OwnedWindow {
        window,
        shown: facts.visible && !facts.cloaked,
        tool: facts.ex_style & WS_EX_TOOLWINDOW != 0,
        area: sys_size(window, sys::desktop::is_minimized(window)).map_or(0, |(w, h)| {
            u64::try_from(w.max(0).saturating_mul(h.max(0))).unwrap_or(0)
        }),
        listed: is_switcher_window(&facts),
    }
}

/// A window's size with no change of DPI context: its outer rectangle's, or for a minimized
/// window its restored rectangle's (its own is the small one Windows parks it in).
#[cfg(windows)]
fn sys_size(window: WindowId, minimized: bool) -> Option<(i64, i64)> {
    if minimized {
        sys::desktop::normal_size_unscaled(window)
    } else {
        sys::desktop::outer_size_unscaled(window)
    }
}

/// Asks Windows to bring a window to the foreground. Returns whether Windows agreed.
///
/// **What it does.** If the window still exists and is visible: `SetForegroundWindow`; and
/// only if Windows agreed and the window is minimized, `ShowWindowAsync(SW_RESTORE)` (posted, so
/// a window that has stopped responding cannot stall the call). Nothing else. It attaches no
/// thread's input to another's, presses no key, moves no pointer and changes no system setting,
/// so it needs no [`InputLease`](crate::InputLease) and cannot leave anything held.
///
/// The order is deliberate. A refusal leaves every window as it was: a minimized window is not
/// restored behind whatever is in front. Windows does not restore a minimized window when it
/// makes it the foreground window, which is why the restore follows.
///
/// **Its limit.** Windows lets a process set the foreground window only in some cases: it is
/// the foreground process itself, the foreground process started it, it received the last input
/// event, no window is in the foreground, or the foreground process allowed it
/// (`AllowSetForegroundWindow`). A host running in the background is usually none of these. Then
/// Windows flashes the window's taskbar button instead and this returns false; the flash is the
/// only thing that happened. Windows also makes the same exception after an Alt key press; that
/// is injected input and belongs to whoever holds the lease, so this function does not do it. A
/// host that holds the lease calls [`Injector::bring_forward`](crate::Injector::bring_forward)
/// instead, which sends the masked Alt tap in order with the client's keys and attaches to the
/// foreground thread for the request.
///
/// A true return means Windows accepted the request; the change of foreground follows at once
/// but is the target's to complete, and a minimized window's restore is posted, not awaited.
/// Read [`foreground_app`] to confirm it. False also for a window that has closed, is hidden,
/// or belongs to another desktop.
#[cfg(windows)]
pub fn activate(window: WindowId) -> bool {
    if !sys::desktop::is_window(window) || !sys::desktop::is_visible(window) {
        return false;
    }
    let agreed = sys::desktop::set_foreground(window);
    if agreed && sys::desktop::is_minimized(window) {
        let _ = sys::desktop::restore(window);
    }
    agreed
}

/// Where a window is now: the rectangle it is drawn in and its client area, in desktop pixels.
///
/// A poll, and cheap (a handful of calls, none of which sends the window a message, so a window
/// that has stopped responding cannot stall it). Windows tells a process about another
/// process's window moving only through a hook, which is the host's to own, so a host that maps
/// pointer input onto a stream of a window calls this as often as it needs the rectangle to
/// follow the window (for example before each batch of pointer events, or on a timer while the
/// stream runs) and passes [`WindowBounds::target`] to the injector.
///
/// The frame is what DWM reports as the window's extended frame bounds
/// (`DWMWA_EXTENDED_FRAME_BOUNDS`), which is in physical pixels whatever the calling process's
/// DPI awareness. The client area is read under a per-monitor-aware thread context for this
/// call alone, so it is in the same pixels; the thread's own context is put back before the call
/// returns. That context is per-monitor v2 (Windows 10 1703 and later), or per-monitor v1 where
/// Windows refuses v2 (1607). Where it refuses both, nothing is changed and the client area is
/// in the calling thread's own units: physical pixels if the host process is per-monitor aware,
/// otherwise scaled ones on a scaled display. The frame is right in every case.
///
/// **A window with no area.** The frame (and with it the client area) is empty for a window
/// that has no area now, as DWM draws it: one being shown, closed or laid out, even one that
/// [`running_apps`] listed a moment before (see there; a system prompt has been seen doing
/// this). That is what is there, not an error, so it is reported as it is:
/// [`WindowBounds::target`] is then `None`, and a host waits for a frame with an area before
/// it streams the window or maps input onto it.
///
/// `None` for a window that has closed, and for one the compositor does not draw.
#[cfg(windows)]
pub fn window_bounds(window: WindowId) -> Option<WindowBounds> {
    if !sys::desktop::is_window(window) {
        return None;
    }
    let frame = sys::desktop::frame_bounds(window)?;
    Some(WindowBounds::from_edges(
        frame,
        sys::desktop::client_bounds(window),
        sys::desktop::is_minimized(window),
    ))
}

/// Where a window is and the room it has: its outer rectangle, its visible frame, its state, and
/// the work area and DPI of the monitor it is on. See [`WindowLayout`] for each, and
/// [`WindowLayout::fit_to_aspect`] for fitting it to a client's screen.
///
/// Everything is in physical desktop pixels: the frame comes from DWM, which reports physical
/// pixels to every caller, and the outer rectangle, the monitor and its DPI are read under a
/// per-monitor-aware thread context for this call alone, as [`window_bounds`] reads the client
/// area (with the same fallback on a Windows that refuses it).
///
/// A poll, and cheap: a dozen calls, none of which sends the window a message, so a window
/// that has stopped responding cannot stall it. Reading the integrity level of the window's
/// process opens it and its token for a query.
///
/// For an app whose switcher entry has no area, read the layout of [`AppWindow::content`].
///
/// `None` for a window that has closed, and when Windows has no monitor for it.
#[cfg(windows)]
pub fn window_layout(window: WindowId) -> Option<WindowLayout> {
    if !sys::desktop::is_window(window) {
        return None;
    }
    let rect = |e: [i32; 4]| TargetRect::from_edges(e[0], e[1], e[2], e[3]);
    let outer = rect(sys::desktop::window_rect(window)?);
    let monitor = sys::desktop::monitor_of(window)?;
    let pid = sys::desktop::window_process(window)?;
    let own_process = pid == sys::desktop::current_process_id();
    Some(WindowLayout {
        outer,
        frame: sys::desktop::frame_bounds(window).map_or(outer, rect),
        work_area: rect(monitor.work),
        monitor: rect(monitor.bounds),
        monitor_dpi: monitor.dpi,
        dpi_awareness: sys::desktop::window_awareness(window),
        window_dpi: sys::desktop::window_dpi(window),
        maximized: sys::desktop::is_maximized(window),
        minimized: sys::desktop::is_minimized(window),
        resizable: sys::desktop::style(window) & WS_THICKFRAME != 0,
        own_process,
        higher_integrity: !own_process
            && outranks_caller(
                sys::desktop::process_integrity(pid),
                sys::desktop::own_integrity(),
            ),
    })
}

/// What reading the integrity level of the window's process gives, as
/// [`WindowLayout::higher_integrity`] weighs it: for diagnosing why a window is or is not taken
/// as one the caller may not change. `None` for a window that has closed.
#[cfg(windows)]
pub fn window_integrity(window: WindowId) -> Option<IntegrityRead> {
    let pid = sys::desktop::window_process(window)?;
    Some(sys::desktop::process_integrity(pid))
}

/// Restores a maximized or minimized window to its normal size and place
/// (`ShowWindowAsync(SW_RESTORE)`; a second one for a window minimized from maximized, which the
/// first brings back maximized), and waits up to [`RESTORE_WAIT`] for it to get there. Returns
/// whether the window is now neither maximized nor minimized; true at once for a window that
/// already was.
///
/// **What it does.** Windows carries out `SW_RESTORE` on the window's own thread, so the
/// request is posted and this function polls the window's state (`IsZoomed`, `IsIconic`) every
/// few milliseconds until it changes or the wait runs out. A responsive app restores in a frame
/// or two. `SW_RESTORE` also activates the window, if Windows lets the window's app take the
/// foreground; a restored minimized window comes to the front.
///
/// **It sleeps on the calling thread** while it waits, up to [`RESTORE_WAIT`]: call it from a
/// worker thread, never from a UI or stream thread.
///
/// **A window that has stopped responding** is refused (false, nothing posted) when Windows
/// already reports it as hung (`IsHungAppWindow`: no message taken for about five seconds), and
/// otherwise costs the caller [`RESTORE_WAIT`] at most: the request stays posted and the window
/// restores when its app wakes, but this returns false. The caller never waits longer than that
/// on the window.
///
/// False also, with nothing done, for a window that has closed, one of the caller's own process
/// and one Windows will not let the caller change ([`WindowLayout::higher_integrity`]); and at
/// once when Windows refuses to post the request (`ShowWindowAsync` fails).
///
/// **A window whose rights could not be read** ([`IntegrityRead::ProcessDenied`], see
/// [`WindowLayout::higher_integrity`]) is tried. If Windows refuses the post, this returns false
/// at once. If it accepts the post and then drops it (as it may for a window it keeps the caller
/// from changing), nothing tells that apart from a slow app, and this waits out
/// [`RESTORE_WAIT`]. It does not give up sooner on such a window, because the usual one is a
/// game with hardened access rights, which may well take longer than 100 ms to restore.
#[cfg(windows)]
pub fn restore_window(window: WindowId) -> bool {
    let Some(layout) = window_layout(window) else {
        return false;
    };
    if !layout.placeable() {
        return false;
    }
    let state = || {
        (
            sys::desktop::is_maximized(window),
            sys::desktop::is_minimized(window),
        )
    };
    let (maximized, mut from_minimized) = state();
    if !maximized && !from_minimized {
        return true;
    }
    if sys::desktop::is_hung(window) || !sys::desktop::restore(window) {
        return false;
    }
    let started = std::time::Instant::now();
    loop {
        match state() {
            (false, false) => return true,
            // A window minimized from maximized is restored to maximized: once there, restore
            // it once more.
            (true, false) if from_minimized => {
                from_minimized = false;
                if !sys::desktop::restore(window) {
                    return false;
                }
            }
            _ => {}
        }
        if started.elapsed() >= RESTORE_WAIT || !sys::desktop::is_window(window) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Moves and sizes a window so its outer rectangle is `rect`, in physical desktop pixels. Returns
/// whether Windows accepted the request.
///
/// **What it does.** `SetWindowPos` with `SWP_NOZORDER | SWP_NOACTIVATE |
/// SWP_ASYNCWINDOWPOS`: the window keeps its place in the Z order and is not activated, and the
/// request is posted to the window's thread, so an app that has stopped responding cannot block
/// the caller (it moves when it wakes). A move that keeps the size adds `SWP_NOSIZE`.
///
/// **Scaling.** `rect` is in physical pixels, as [`window_layout`] reads them. For a window
/// Windows does not stretch (any window at 100 %, and every per-monitor-aware window) the
/// request is made in those, under a per-monitor-aware thread context. For a DPI-unaware or
/// system-aware window that Windows stretches on a scaled monitor it is made in the window's
/// own logical coordinates ([`logical_rect`]), under a thread context of the window's
/// awareness, so the place does not depend on which thread Windows reads the posted request
/// on; see [`rect_space`] for why and for the cases refused. Rounding to logical units can
/// leave the size a pixel or two off at 125 % to 200 %.
///
/// [`try_set_window_rect`] says why a request was not made.
///
/// **The outer rectangle, not the visible frame.** `rect` includes the invisible resize borders
/// around the window. A caller that wants the visible frame at a given place adds back the
/// difference between [`WindowLayout::outer`] and [`WindowLayout::frame`] on each side;
/// [`WindowLayout::fit_to_aspect`] does that.
///
/// A true return means the request was posted; the app may still refuse or round the size
/// (a minimum or maximum size of its own). Read [`window_layout`] again, after a moment, to see
/// what it took.
///
/// False, with nothing done, for an empty `rect`, a window that has closed, one of the
/// caller's own process, one Windows will not let the caller change
/// ([`WindowLayout::higher_integrity`]), one that is maximized or minimized
/// ([`restore_window`] first), one that is not [`resizable`](WindowLayout::resizable) when
/// `rect` would change its size (moving it is allowed), a system-aware window [`rect_space`]
/// finds no safe coordinates for, and a window Windows stretches (so placed in logical
/// coordinates) when `rect` would take it off the monitor it is on: those coordinates are
/// converted with that monitor's scale, which is wrong on another. Move such a window to
/// another monitor in two steps, or not at all. A window placed in physical pixels (any window
/// at 100 %, every per-monitor-aware window) may be moved anywhere.
///
/// The window is read again just before the request, and a window that closed in between is
/// refused; one that closed in the moment after, and whose handle Windows gave to a new
/// window, would be moved instead. Windows reuses handles slowly, so this is left as it is.
#[cfg(windows)]
pub fn set_window_rect(window: WindowId, rect: TargetRect) -> bool {
    try_set_window_rect(window, rect).is_ok()
}

/// [`set_window_rect`], saying why nothing was requested or why Windows refused: for a host's
/// log, and for diagnosing a placement that did not happen.
#[cfg(windows)]
pub fn try_set_window_rect(window: WindowId, rect: TargetRect) -> Result<(), PlacementRefusal> {
    if !rect.is_valid() {
        return Err(PlacementRefusal::EmptyRect);
    }
    let layout = window_layout(window).ok_or(PlacementRefusal::NoWindow)?;
    if layout.own_process {
        return Err(PlacementRefusal::OwnProcess);
    }
    if layout.higher_integrity {
        return Err(PlacementRefusal::HigherIntegrity);
    }
    if layout.maximized {
        return Err(PlacementRefusal::Maximized);
    }
    if layout.minimized {
        return Err(PlacementRefusal::Minimized);
    }
    let resized = rect.width != layout.outer.width || rect.height != layout.outer.height;
    if resized && !layout.resizable {
        return Err(PlacementRefusal::NotResizable);
    }
    let own_system_dpi = match layout.dpi_awareness {
        Some(DpiAwareness::SystemAware) => sys::desktop::system_dpi(),
        _ => None,
    };
    let space = rect_space(
        layout.dpi_awareness,
        layout.window_dpi,
        layout.monitor_dpi,
        own_system_dpi,
    )
    .ok_or(PlacementRefusal::NoSafeCoordinates)?;
    if matches!(space, RectSpace::Logical { .. }) && !layout.stays_on_monitor(&rect) {
        return Err(PlacementRefusal::OtherMonitor);
    }
    sys::desktop::set_window_rect_async(window, rect, space, !resized)
}

/// Whether the interactive desktop can take input now. A poll, by documented calls only:
///
/// - the process's window station by name (`GetProcessWindowStation`,
///   `GetUserObjectInformationW`): anything but `WinSta0` has no interactive desktop;
/// - the session's connection and lock state (`WTSQuerySessionInformationW` with
///   `WTSSessionInfoEx`);
/// - the desktop that has the input, by name (`OpenInputDesktop`), against the calling thread's
///   own (`GetThreadDesktop`). A user's process may not open the secure desktop, and that
///   refusal is how it is told.
///
/// The order matters: a detached session is told first, then the lock, and only an unlocked,
/// connected session is judged by its desktops. So `Locked` never depends on the desktop names,
/// and `SecureDesktop` always means "not reported as locked".
///
/// See [`SessionState`] for what each answer means and what cannot be told, and
/// [`classify_session`] for the rule itself.
#[cfg(windows)]
pub fn session_state() -> SessionState {
    let session = sys::desktop::session_info();
    classify_session(&SessionFacts {
        interactive_station: sys::desktop::station_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("WinSta0")),
        connected: session.map(|info| info.connected),
        locked: session.and_then(|info| info.locked),
        input_desktop: sys::desktop::input_desktop_name(),
        own_desktop: sys::desktop::thread_desktop_name(),
    })
}

/// The Windows version as `major.minor.build` ("10.0.26200"; Windows 11 is version 10.0 with a
/// build of 22000 or more).
///
/// Read with `RtlGetVersion`, which reports the running system's version whatever the
/// executable's manifest declares. (`GetVersionExW` and the version helper functions answer
/// 6.2 to a program whose manifest does not name Windows 8.1 or 10.) "unknown" if the call
/// fails, which it is not documented to do.
#[cfg(windows)]
pub fn os_version() -> String {
    match sys::desktop::os_version() {
        Some((major, minor, build)) => format_version(major, minor, build),
        None => "unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::testing::FakeLayout;

    /// A layout whose unshifted letters sit where `rows` puts them: the three letter rows of a
    /// keyboard, left to right, as characters at the US positions `US_ROWS` names.
    fn letters(name: &'static str, rows: [&str; 3]) -> FakeLayout {
        const US_ROWS: [&str; 3] = ["qwertyuiop", "asdfghjkl;", "zxcvbnm,./"];
        let mut keys = Vec::new();
        for (row, us_row) in rows.iter().zip(US_ROWS) {
            for (typed, us) in row.chars().zip(us_row.chars()) {
                let hid = match us {
                    'a'..='z' => 0x04 + (us as u16 - 'a' as u16),
                    ';' => 0x33,
                    ',' => 0x36,
                    '.' => 0x37,
                    _ => 0x38,
                };
                // A virtual key of its own per position: letters where the layout has letters.
                let vk = if typed.is_ascii_alphabetic() {
                    typed.to_ascii_uppercase() as u16
                } else {
                    0xB0 + hid
                };
                keys.push((typed, vk, keys::hid_to_scan(hid), 0));
                if typed.is_alphabetic() {
                    keys.push((typed.to_ascii_uppercase(), vk, keys::hid_to_scan(hid), 1));
                }
            }
        }
        FakeLayout::new(name, &keys)
    }

    fn family_of(rows: [&str; 3]) -> Option<LayoutFamily> {
        let info = layout_info(&letters("test", rows), "00000409", None);
        layout_family(&info.labels)
    }

    #[test]
    fn families_from_the_top_row() {
        assert_eq!(
            family_of(["qwertyuiop", "asdfghjkl;", "zxcvbnm,./"]),
            Some(LayoutFamily::Qwerty)
        );
        assert_eq!(
            family_of(["azertyuiop", "qsdfghjklm", "wxcvbn,;:!"]),
            Some(LayoutFamily::Azerty)
        );
        assert_eq!(
            family_of(["qwertzuiop", "asdfghjklö", "yxcvbnm,.-"]),
            Some(LayoutFamily::Qwertz)
        );
        assert_eq!(
            family_of(["',.pyfgcrl", "aoeuidhtns", ";qjkxbmwvz"]),
            Some(LayoutFamily::Dvorak)
        );
        assert_eq!(
            family_of(["qwfpgjluy;", "arstdhneio", "zxcvbkm,./"]),
            Some(LayoutFamily::Colemak)
        );
        // Another script, and a layout with a key missing from the row.
        assert_eq!(family_of(["йцукенгшщз", "фывапролдж", "ячсмитьбю."]), None);
        assert_eq!(family_of(["qwert", "asdfghjkl;", "zxcvbnm,./"]), None);
    }

    #[test]
    fn family_names_are_the_wire_names() {
        let names: Vec<_> = [
            LayoutFamily::Qwerty,
            LayoutFamily::Azerty,
            LayoutFamily::Qwertz,
            LayoutFamily::Dvorak,
            LayoutFamily::Colemak,
        ]
        .map(LayoutFamily::as_str)
        .into();
        assert_eq!(names, ["QWERTY", "AZERTY", "QWERTZ", "Dvorak", "Colemak"]);
    }

    #[test]
    fn layout_info_labels_keys_by_position() {
        let info = layout_info(
            &letters("French", ["azertyuiop", "qsdfghjklm", "wxcvbn,;:!"]),
            "0000040C",
            Some("fr-FR".into()),
        );
        assert_eq!(info.id, "0000040C");
        assert_eq!(info.name, "French");
        assert_eq!(info.short.as_deref(), Some("AZERTY"));
        assert_eq!(info.locale.as_deref(), Some("fr-FR"));
        // HID 0x14 is the key that types Q on a US keyboard: A here, with its capital.
        assert_eq!(info.labels["20"], ["a", "A"]);
        // HID 0x33 (US ;) types m; HID 0x36 (US ,) types ; and has no shifted character here.
        assert_eq!(info.labels["51"], ["m", "M"]);
        assert_eq!(info.labels["54"], [";", ""]);
        // Keys the layout does not have are left out: no digits in this fake.
        assert!(!info.labels.contains_key("30"));
        assert_eq!(info.labels.len(), 30);
    }

    #[test]
    fn layout_info_of_the_us_fake() {
        let info = layout_info(&FakeLayout::us(), "00000409", None);
        assert_eq!(info.short.as_deref(), Some("QWERTY"));
        assert_eq!(info.labels["30"], ["1", "!"]);
        assert_eq!(info.labels["46"], ["=", "+"]);
        assert_eq!(info.locale, None);
    }

    /// A layout with one dead key and one key that types a control character.
    struct Odd;

    impl KeyLayout for Odd {
        fn vk_key_scan(&self, _unit: u16) -> Option<(u16, u8)> {
            None
        }
        fn scan_from_vk(&self, _vk: u16) -> u16 {
            0
        }
        fn vk_from_scan(&self, scan: u16) -> u16 {
            match scan {
                0x1A => 0xDD,
                0x1B => 0xBA,
                _ => 0,
            }
        }
        fn translate(&self, vk: u16, _scan: u16, shift: bool, _caps: bool) -> Option<String> {
            match (vk, shift) {
                (0xBA, false) => Some("\u{1b}".into()),
                (0xBA, true) => Some("$".into()),
                _ => None,
            }
        }
        fn dead_key(&self, vk: u16, _scan: u16, shift: bool) -> Option<String> {
            (vk == 0xDD).then(|| if shift { "¨" } else { "^" }.to_owned())
        }
        fn name(&self) -> String {
            "Odd".into()
        }
    }

    #[test]
    fn dead_keys_show_their_accent_and_control_characters_nothing() {
        let info = layout_info(&Odd, "0000040C", None);
        assert_eq!(info.labels["47"], ["^", "¨"]);
        assert_eq!(info.labels["48"], ["", "$"]);
        assert_eq!(info.labels.len(), 2);
        assert_eq!(info.short, None);
    }

    #[test]
    fn labelled_keys_are_the_character_keys() {
        let keys: Vec<u16> = labelled_keys().collect();
        assert_eq!(keys.len(), 49);
        assert!(keys.contains(&0x04) && keys.contains(&0x27) && keys.contains(&0x32));
        assert!(keys.contains(&0x64));
        // Not Return, Escape, Backspace, Tab, Space or Caps Lock.
        assert!((0x28..=0x2C).all(|hid| !keys.contains(&hid)) && !keys.contains(&0x39));
        assert!(keys.iter().all(|hid| keys::hid_to_scan(*hid) != 0));
        // The US backslash key and the ISO key beside Return are one key to Windows.
        assert_eq!(keys::hid_to_scan(0x31), keys::hid_to_scan(0x32));
    }

    fn window(ex_style: u32) -> WindowFacts {
        WindowFacts {
            visible: true,
            cloaked: false,
            titled: true,
            owned: false,
            shell_desktop: false,
            ex_style,
        }
    }

    #[test]
    fn switcher_leaves_out_the_shell_desktop() {
        assert!(is_shell_desktop_class("Progman"));
        assert!(is_shell_desktop_class("WorkerW"));
        assert!(is_shell_desktop_class("progman"));
        assert!(!is_shell_desktop_class("Notepad"));
        assert!(!is_shell_desktop_class("Shell_TrayWnd"));
        assert!(!is_shell_desktop_class(""));
        // "Program Manager": visible, titled, unowned, no style that would leave it out.
        let desktop = WindowFacts {
            shell_desktop: true,
            ..window(0)
        };
        assert!(!is_switcher_window(&desktop));
        assert!(!is_switcher_window(&WindowFacts {
            ex_style: WS_EX_APPWINDOW,
            ..desktop
        }));
    }

    #[test]
    fn switcher_lists_plain_application_windows() {
        assert!(is_switcher_window(&window(0)));
        // Other style bits do not matter (WS_EX_WINDOWEDGE, WS_EX_ACCEPTFILES).
        assert!(is_switcher_window(&window(0x0000_0110)));
    }

    #[test]
    fn switcher_leaves_out_what_the_user_cannot_see() {
        let hidden = WindowFacts {
            visible: false,
            ..window(0)
        };
        let cloaked = WindowFacts {
            cloaked: true,
            ..window(0)
        };
        let untitled = WindowFacts {
            titled: false,
            ..window(0)
        };
        for facts in [hidden, cloaked, untitled] {
            assert!(!is_switcher_window(&facts), "{facts:?}");
            // Not even when the window asks for a taskbar button.
            let forced = WindowFacts {
                ex_style: WS_EX_APPWINDOW,
                ..facts
            };
            assert!(!is_switcher_window(&forced), "{forced:?}");
        }
    }

    #[test]
    fn switcher_follows_the_taskbar_rule() {
        let owned = WindowFacts {
            owned: true,
            ..window(0)
        };
        assert!(!is_switcher_window(&owned));
        assert!(!is_switcher_window(&window(WS_EX_TOOLWINDOW)));
        assert!(!is_switcher_window(&window(WS_EX_NOACTIVATE)));
        // WS_EX_APPWINDOW overrides each of the three.
        assert!(is_switcher_window(&WindowFacts {
            ex_style: WS_EX_APPWINDOW,
            ..owned
        }));
        assert!(is_switcher_window(&window(
            WS_EX_APPWINDOW | WS_EX_TOOLWINDOW
        )));
        assert!(is_switcher_window(&window(
            WS_EX_APPWINDOW | WS_EX_NOACTIVATE
        )));
    }

    fn session(input: Option<&str>) -> SessionFacts {
        SessionFacts {
            interactive_station: true,
            connected: Some(true),
            locked: Some(false),
            input_desktop: input.map(str::to_owned),
            own_desktop: Some("Default".into()),
        }
    }

    #[test]
    fn session_is_ready_when_the_input_is_on_our_desktop() {
        assert_eq!(
            classify_session(&session(Some("Default"))),
            SessionState::Ready
        );
        assert_eq!(
            classify_session(&session(Some("default"))),
            SessionState::Ready
        );
        // Windows will not say whether it is connected or locked: the desktop decides.
        let unknown = SessionFacts {
            connected: None,
            locked: None,
            ..session(Some("Default"))
        };
        assert_eq!(classify_session(&unknown), SessionState::Ready);
        // Our own desktop's name cannot be read: applications run on "Default".
        let unnamed = SessionFacts {
            own_desktop: None,
            ..session(Some("Default"))
        };
        assert_eq!(classify_session(&unnamed), SessionState::Ready);
    }

    #[test]
    fn session_on_another_desktop_is_the_secure_desktop() {
        // A user's process may not open the secure desktop.
        assert_eq!(
            classify_session(&session(None)),
            SessionState::SecureDesktop
        );
        assert_eq!(
            classify_session(&session(Some("Winlogon"))),
            SessionState::SecureDesktop
        );
        assert_eq!(
            classify_session(&session(Some("Screen-saver"))),
            SessionState::SecureDesktop
        );
        // A process that itself runs on the desktop that has the input can inject there.
        let on_winlogon = SessionFacts {
            own_desktop: Some("Winlogon".into()),
            ..session(Some("Winlogon"))
        };
        assert_eq!(classify_session(&on_winlogon), SessionState::Ready);
    }

    #[test]
    fn session_lock_wins_over_the_desktop() {
        for input in [None, Some("Winlogon"), Some("Default")] {
            let locked = SessionFacts {
                locked: Some(true),
                ..session(input)
            };
            assert_eq!(classify_session(&locked), SessionState::Locked);
        }
    }

    #[test]
    fn session_without_a_desktop_is_detached() {
        let service = SessionFacts {
            interactive_station: false,
            ..session(Some("Default"))
        };
        assert_eq!(classify_session(&service), SessionState::Detached);
        // A disconnected remote session is also locked; detached is the more useful answer.
        let disconnected = SessionFacts {
            connected: Some(false),
            locked: Some(true),
            ..session(None)
        };
        assert_eq!(classify_session(&disconnected), SessionState::Detached);
        assert_eq!(
            classify_session(&SessionFacts::default()),
            SessionState::Detached
        );
    }

    #[test]
    fn exe_names() {
        let path = Path::new(r"C:\Program Files\Paint\paint.exe");
        assert_eq!(exe_name(path).as_deref(), Some("paint.exe"));
        assert_eq!(
            exe_name(Path::new("C:/tools/a.exe")).as_deref(),
            Some("a.exe")
        );
        assert_eq!(exe_name(Path::new("a.exe")).as_deref(), Some("a.exe"));
        assert_eq!(exe_name(Path::new(r"C:\tools\")), None);
        assert!(is_frame_host(Some(Path::new(
            r"C:\Windows\System32\applicationframehost.exe"
        ))));
        assert!(!is_frame_host(Some(path)));
        assert!(!is_frame_host(None));
        let app = AppWindow {
            window: WindowId(0x1f0a2),
            pid: 4,
            exe_path: Some(path.to_owned()),
            title: "Untitled".into(),
            minimized: false,
            content: WindowId(0x1f0a2),
        };
        assert_eq!(app.exe_name().as_deref(), Some("paint.exe"));
        assert_eq!(format!("{:?}", app.window), "WindowId(0x1f0a2)");
    }

    #[test]
    fn native_ids_round_trip() {
        for handle in [1isize, 0x1f0a2, 0x7fff_fff1, -2, isize::MAX, isize::MIN] {
            let window = WindowId(handle);
            assert_eq!(WindowId::from_native_id(window.native_id()), Some(window));
        }
        assert_eq!(WindowId(0x1f0a2).native_id(), 0x1f0a2);
        // A handle with its top bit set is sign-extended, as Windows does between 32 and 64 bits.
        assert_eq!(WindowId(-2).native_id(), u64::MAX - 1);
        assert_eq!(WindowId::from_native_id(0), None);
        let wide = 0x0000_0001_0000_0000u64;
        if isize::BITS == 32 {
            assert_eq!(WindowId::from_native_id(wide), None);
        } else {
            assert_eq!(
                WindowId::from_native_id(wide),
                Some(WindowId(0x1_0000_0000))
            );
        }
    }

    #[test]
    fn window_bounds_from_edges() {
        // An ordinary window: the client area lies inside the frame.
        let bounds =
            WindowBounds::from_edges([100, 50, 900, 650], Some([101, 81, 899, 649]), false);
        assert_eq!(bounds.frame, TargetRect::new(100, 50, 800, 600));
        assert_eq!(bounds.client, TargetRect::new(101, 81, 798, 568));
        assert_eq!(bounds.target(), Some(bounds.frame));
        // A window that draws its own frame reports a client area past what is drawn.
        let own = WindowBounds::from_edges([100, 50, 900, 650], Some([92, 50, 908, 658]), false);
        assert_eq!(own.client, own.frame);
        // No client area read: the frame stands in.
        let bare = WindowBounds::from_edges([-1920, 0, 0, 1080], None, false);
        assert_eq!(bare.client, bare.frame);
        assert_eq!(bare.target(), Some(TargetRect::new(-1920, 0, 1920, 1080)));
    }

    #[test]
    fn a_minimized_or_empty_window_is_no_target() {
        let parked = [-32000, -32000, -31840, -31972];
        let minimized = WindowBounds::from_edges(parked, Some(parked), true);
        assert!(minimized.minimized);
        assert_eq!(minimized.target(), None);
        let empty = WindowBounds::from_edges([10, 10, 10, 10], None, false);
        assert_eq!(empty.target(), None);
    }

    /// A restored window on a 1920 x 1080 monitor with a 48-pixel taskbar at the bottom, with
    /// the invisible borders Windows 11 gives it at 100 %: 7 pixels left, right and below,
    /// none above.
    fn placed(frame: TargetRect) -> WindowLayout {
        WindowLayout {
            outer: TargetRect::new(frame.x - 7, frame.y, frame.width + 14, frame.height + 7),
            frame,
            work_area: TargetRect::new(0, 0, 1920, 1032),
            monitor: TargetRect::new(0, 0, 1920, 1080),
            monitor_dpi: Some(96),
            dpi_awareness: Some(DpiAwareness::PerMonitorAware),
            window_dpi: Some(96),
            maximized: false,
            minimized: false,
            resizable: true,
            own_process: false,
            higher_integrity: false,
        }
    }

    /// The frame `fit_to_aspect`'s outer rectangle gives the window `layout` describes.
    fn fitted_frame(layout: &WindowLayout, outer: TargetRect) -> TargetRect {
        TargetRect::new(
            outer.x + (layout.frame.x - layout.outer.x),
            outer.y + (layout.frame.y - layout.outer.y),
            outer.width - (layout.outer.width - layout.frame.width),
            outer.height - (layout.outer.height - layout.frame.height),
        )
    }

    #[test]
    fn fit_fills_the_height_for_a_narrower_aspect() {
        let layout = placed(TargetRect::new(300, 200, 800, 600));
        // 4:3 in 1920 x 1032: the height decides, 1376 x 1032, centred across.
        let outer = layout.fit_to_aspect(4, 3).unwrap();
        let frame = fitted_frame(&layout, outer);
        assert_eq!(frame, TargetRect::new(272, 0, 1376, 1032));
        // The invisible borders go back around it: past the work area below, as when maximized.
        assert_eq!(outer, TargetRect::new(265, 0, 1390, 1039));
        // A tablet's screen in portrait.
        let portrait = fitted_frame(&layout, layout.fit_to_aspect(3, 4).unwrap());
        assert_eq!(portrait, TargetRect::new(573, 0, 774, 1032));
    }

    #[test]
    fn fit_fills_the_width_for_a_wider_aspect() {
        let layout = placed(TargetRect::new(10, 10, 640, 480));
        // 21:9 in 1920 x 1032: the width decides, 1920 x 822 (822.86 rounded down).
        let frame = fitted_frame(&layout, layout.fit_to_aspect(21, 9).unwrap());
        assert_eq!(frame, TargetRect::new(0, 105, 1920, 822));
        // An aspect exactly the work area's fills it.
        let full = fitted_frame(&layout, layout.fit_to_aspect(1920, 1032).unwrap());
        assert_eq!(full, layout.work_area);
    }

    #[test]
    fn fit_keeps_the_aspect_and_stays_in_the_work_area() {
        let mut layout = placed(TargetRect::new(0, 0, 500, 500));
        for work in [
            TargetRect::new(0, 0, 1920, 1032),
            TargetRect::new(-2560, -200, 2560, 1400),
            TargetRect::new(1920, 0, 1080, 1872),
            TargetRect::new(0, 0, 1366, 728),
        ] {
            layout.work_area = work;
            for (aw, ah) in [(4, 3), (3, 4), (16, 10), (2732, 2048), (19, 9), (1, 1)] {
                let frame = fitted_frame(&layout, layout.fit_to_aspect(aw, ah).unwrap());
                assert_eq!(frame.clipped_to(&work), frame, "{work:?} {aw}:{ah}");
                // One side fills the work area and the other is within a pixel of the aspect.
                assert!(frame.width == work.width || frame.height == work.height);
                let exact = f64::from(frame.width) * f64::from(ah) / f64::from(aw);
                assert!((f64::from(frame.height) - exact).abs() < 1.0 + f64::EPSILON);
                // Centred, to within the half pixel an odd difference leaves.
                let gap_left = frame.x - work.x;
                let gap_right = work.x + work.width - (frame.x + frame.width);
                let gap_top = frame.y - work.y;
                let gap_bottom = work.y + work.height - (frame.y + frame.height);
                assert!((gap_left - gap_right).abs() <= 1 && (gap_top - gap_bottom).abs() <= 1);
            }
        }
    }

    #[test]
    fn fit_uses_the_borders_the_window_has() {
        // A window that draws its own frame has no invisible borders.
        let mut layout = placed(TargetRect::new(0, 0, 500, 500));
        layout.outer = layout.frame;
        assert_eq!(
            layout.fit_to_aspect(4, 3),
            Some(TargetRect::new(272, 0, 1376, 1032))
        );
        // At 150 % the borders are wider: 11 pixels.
        let mut scaled = placed(TargetRect::new(100, 100, 900, 700));
        scaled.outer = TargetRect::new(89, 100, 922, 711);
        let outer = scaled.fit_to_aspect(4, 3).unwrap();
        assert_eq!(outer, TargetRect::new(261, 0, 1398, 1043));
        assert_eq!(
            fitted_frame(&scaled, outer),
            TargetRect::new(272, 0, 1376, 1032)
        );
    }

    #[test]
    fn fit_refuses_what_it_cannot_tell() {
        let layout = placed(TargetRect::new(300, 200, 800, 600));
        assert_eq!(layout.fit_to_aspect(0, 3), None);
        assert_eq!(layout.fit_to_aspect(4, 0), None);
        for changed in [
            WindowLayout {
                maximized: true,
                ..layout
            },
            WindowLayout {
                minimized: true,
                ..layout
            },
            WindowLayout {
                resizable: false,
                ..layout
            },
            WindowLayout {
                work_area: TargetRect::new(0, 0, 0, 1032),
                ..layout
            },
            WindowLayout {
                frame: TargetRect::new(0, 0, 10, 0),
                ..layout
            },
        ] {
            assert_eq!(changed.fit_to_aspect(4, 3), None, "{changed:?}");
        }
        // A rectangle Windows could not take is no answer either.
        let far = WindowLayout {
            work_area: TargetRect::new(i32::MAX - 100, 0, 100, 100),
            ..layout
        };
        assert_eq!(far.fit_to_aspect(1, 1), None);
        // An aspect so extreme it rounds to nothing still gives a pixel.
        let thin = fitted_frame(&layout, layout.fit_to_aspect(1, u32::MAX).unwrap());
        assert_eq!((thin.width, thin.height), (1, 1032));
    }

    #[test]
    fn a_fitted_window_is_left_alone() {
        let layout = placed(TargetRect::new(272, 0, 1376, 1032));
        let target = layout.fit_to_aspect(4, 3).unwrap();
        assert_eq!(target, layout.outer);
        assert!(layout.outer_is_near(&target, 0));
        let nudged = TargetRect::new(target.x + 2, target.y - 1, target.width - 2, target.height);
        assert!(layout.outer_is_near(&nudged, 2));
        assert!(!layout.outer_is_near(&nudged, 1));
        // The far edge counts: same origin, another size.
        let wider = TargetRect::new(target.x, target.y, target.width + 3, target.height);
        assert!(!layout.outer_is_near(&wider, 2));
    }

    #[test]
    fn placeable_windows() {
        let layout = placed(TargetRect::new(0, 0, 500, 500));
        assert!(layout.placeable());
        assert!(
            !WindowLayout {
                own_process: true,
                ..layout
            }
            .placeable()
        );
        assert!(
            !WindowLayout {
                higher_integrity: true,
                ..layout
            }
            .placeable()
        );
        assert_eq!(WS_THICKFRAME, 0x0004_0000);
    }

    #[test]
    fn integrity_decides_what_may_be_placed() {
        use IntegrityRead::{Failed, Level, ProcessDenied, TokenDenied};
        // Medium (0x2000) under high (0x3000): an elevated app, for a caller that is not.
        assert!(outranks_caller(Level(0x3000), Some(0x2000)));
        assert!(!outranks_caller(Level(0x2000), Some(0x2000)));
        assert!(!outranks_caller(Level(0x2000), Some(0x3000)));
        assert!(!outranks_caller(Level(0x1000), Some(0x2000)));
        // An elevated app's token refused to a caller that is not elevated: higher.
        assert!(outranks_caller(TokenDenied, Some(0x2000)));
        assert!(outranks_caller(TokenDenied, Some(0x1000)));
        // An elevated caller is refused only what it may change anyway.
        assert!(!outranks_caller(TokenDenied, Some(HIGH_INTEGRITY)));
        assert!(!outranks_caller(TokenDenied, Some(0x4000)));
        // A process that will not be opened at all (hardened rights, anti-cheat): not taken
        // as higher, at any caller level; Windows decides on the request itself.
        for own in [Some(0x1000), Some(0x2000), Some(HIGH_INTEGRITY), None] {
            assert!(!outranks_caller(ProcessDenied, own));
        }
        // Unknown: the request is made and Windows decides.
        assert!(!outranks_caller(Failed, Some(0x2000)));
        assert!(!outranks_caller(Level(0x4000), None));
        assert!(!outranks_caller(TokenDenied, None));
    }

    #[test]
    fn rect_space_matches_the_window_awareness() {
        use DpiAwareness::{PerMonitorAware, SystemAware, Unaware};
        let physical = Some(RectSpace::Physical);
        let logical = |awareness, window_dpi, monitor_dpi| {
            Some(RectSpace::Logical {
                awareness,
                window_dpi,
                monitor_dpi,
            })
        };
        // Not stretched (every window at 100 %): physical, whatever the awareness.
        for awareness in [
            None,
            Some(Unaware),
            Some(SystemAware),
            Some(PerMonitorAware),
        ] {
            assert_eq!(rect_space(awareness, Some(96), Some(96), None), physical);
        }
        assert_eq!(
            rect_space(Some(SystemAware), Some(120), Some(120), Some(144)),
            physical
        );
        // Per-monitor aware, or unknown: physical, at any scaling.
        assert_eq!(
            rect_space(Some(PerMonitorAware), Some(144), Some(96), Some(96)),
            physical
        );
        assert_eq!(rect_space(None, None, Some(144), None), physical);
        // Stretched unaware: its own logical coordinates.
        for monitor in [120, 144, 192] {
            assert_eq!(
                rect_space(Some(Unaware), Some(96), Some(monitor), None),
                logical(Unaware, 96, monitor)
            );
        }
        // Stretched system aware, drawn for the caller's system DPI: logical.
        assert_eq!(
            rect_space(Some(SystemAware), Some(144), Some(96), Some(144)),
            logical(SystemAware, 144, 96)
        );
        // Drawn for another system DPI, or a DPI unknown: no safe coordinates.
        assert_eq!(
            rect_space(Some(SystemAware), Some(120), Some(144), Some(96)),
            None
        );
        assert_eq!(
            rect_space(Some(SystemAware), None, Some(96), Some(96)),
            None
        );
        assert_eq!(rect_space(Some(Unaware), Some(96), None, None), None);
    }

    #[test]
    fn logical_rects_scale_from_where_the_window_is() {
        // Unaware at 150 %: physical (300, 150) is logical (200, 100).
        let rect = TargetRect::new(0, 0, 1920, 1032);
        assert_eq!(
            logical_rect(rect, (300, 150), (200, 100), 96, 144),
            Some(TargetRect::new(0, 0, 1280, 688))
        );
        // A window on a monitor to the right at 200 %, with its own logical origin there.
        let rect = TargetRect::new(2000, 100, 800, 600);
        assert_eq!(
            logical_rect(rect, (2100, 200), (2050, 150), 96, 192),
            Some(TargetRect::new(2000, 100, 400, 300))
        );
        // Rounded to the nearest pixel, on both sides of the anchor.
        assert_eq!(
            logical_rect(TargetRect::new(-1, 1, 5, 5), (0, 0), (0, 0), 96, 120),
            Some(TargetRect::new(-1, 1, 4, 4))
        );
        // At equal DPIs it only moves by the difference of the origins.
        assert_eq!(
            logical_rect(TargetRect::new(10, 20, 30, 40), (5, 5), (5, 5), 96, 96),
            Some(TargetRect::new(10, 20, 30, 40))
        );
        assert_eq!(logical_rect(rect, (0, 0), (0, 0), 96, 0), None);
        assert_eq!(
            logical_rect(TargetRect::new(0, 0, 1, 1), (0, 0), (0, 0), 1, 1000),
            None
        );
    }

    fn owned(window: isize, area: u64) -> OwnedWindow {
        OwnedWindow {
            window: WindowId(window),
            shown: true,
            tool: false,
            area,
            listed: false,
        }
    }

    #[test]
    fn an_entry_with_no_area_shows_the_window_it_owns() {
        // A legacy app's taskbar window: its main window, not the dialog in front of it.
        let main = owned(0x20, 800 * 600);
        let dialog = owned(0x30, 300 * 200);
        assert_eq!(
            entry_content([dialog, main], false, None),
            Some(main.window)
        );
        // Hidden, cloaked, tool and empty windows do not count.
        let palette = OwnedWindow {
            tool: true,
            ..owned(0x40, 1920 * 1080)
        };
        let hidden = OwnedWindow {
            shown: false,
            ..owned(0x50, 1920 * 1080)
        };
        assert_eq!(
            entry_content([palette, hidden, owned(0x60, 0), dialog], false, None),
            Some(dialog.window)
        );
        // Equals: the front-most.
        assert_eq!(
            entry_content([owned(0x70, 100), owned(0x80, 100)], false, None),
            Some(WindowId(0x70))
        );
    }

    #[test]
    fn a_minimized_entry_with_no_area_shows_the_window_it_hid() {
        // Minimized, a legacy app hides its forms: the largest hidden one is the content.
        let hidden = |window, area| OwnedWindow {
            shown: false,
            ..owned(window, area)
        };
        let (main, dialog) = (hidden(0x20, 800 * 600), hidden(0x30, 300 * 200));
        assert_eq!(entry_content([dialog, main], true, None), Some(main.window));
        assert_eq!(entry_content([dialog, main], false, None), None);
        // Tool windows and windows with no area still do not count.
        let palette = OwnedWindow {
            tool: true,
            ..hidden(0x40, 1920 * 1080)
        };
        assert_eq!(entry_content([palette, hidden(0x50, 0)], true, None), None);
    }

    #[test]
    fn a_minimized_entry_prefers_the_window_it_last_activated() {
        let hidden = |window, area| OwnedWindow {
            shown: false,
            ..owned(window, area)
        };
        // Never shown, larger than the main window: an options form, a splash screen.
        let options = hidden(0x40, 1600 * 1000);
        let (main, dialog) = (hidden(0x20, 800 * 600), hidden(0x30, 300 * 200));
        let all = [options, dialog, main];
        assert_eq!(entry_content(all, true, Some(main)), Some(main.window));
        assert_eq!(entry_content(all, true, Some(dialog)), Some(dialog.window));
        // No last active window it owns (see owned_through): the largest.
        assert_eq!(entry_content(all, true, None), Some(options.window));
        // A last active window that does not qualify is passed over.
        let palette = OwnedWindow {
            tool: true,
            ..hidden(0x50, 100)
        };
        let empty = hidden(0x60, 0);
        let listed = OwnedWindow {
            listed: true,
            ..hidden(0x70, 100)
        };
        for last in [palette, empty, listed] {
            assert_eq!(
                entry_content([options, main, last], true, Some(last)),
                Some(options.window)
            );
        }
        // Not minimized, the last active window does not matter: what is shown does.
        let shown = owned(0x20, 800 * 600);
        assert_eq!(
            entry_content([options, shown], false, Some(options)),
            Some(shown.window)
        );
    }

    /// Owners by window, for the walks along `GW_OWNER`.
    fn owners(pairs: &[(isize, isize)]) -> impl Fn(WindowId) -> Option<WindowId> + '_ {
        move |w| {
            pairs
                .iter()
                .find(|(window, _)| *window == w.0)
                .map(|(_, owner)| WindowId(*owner))
        }
    }

    #[test]
    fn a_minimized_entry_takes_a_window_it_owns_through_another() {
        // 0x10: a legacy app's empty taskbar window. 0x20: a form it owns, hidden. 0x30: the
        // window the app last activated, owned by that form. 0x40: a larger form 0x10 owns and
        // never showed. 0x50: another app's window.
        let tree = [(0x20, 0x10), (0x30, 0x20), (0x40, 0x10), (0x50, 0x60)];
        let owner = owners(&tree);
        let reaches = |w| owned_through(WindowId(w), WindowId(0x10), &owner);
        assert!(reaches(0x20) && reaches(0x30) && reaches(0x40));
        assert!(!reaches(0x50));
        // The entry itself was last active, or the window has gone (no owner read).
        assert!(!reaches(0x10));
        assert!(!reaches(0x99));

        let hidden = |window, area| OwnedWindow {
            shown: false,
            ..owned(window, area)
        };
        let (form, options, content) = (
            hidden(0x20, 640 * 480),
            hidden(0x40, 1600 * 1000),
            hidden(0x30, 800 * 600),
        );
        // Only the windows it owns itself are weighed; the one it last activated, through the
        // form, comes first.
        assert_eq!(
            entry_content([form, options], true, Some(content)),
            Some(content.window)
        );
        // Under the same conditions as one it owns itself.
        let tool = OwnedWindow {
            tool: true,
            ..content
        };
        assert_eq!(
            entry_content([form, options], true, Some(tool)),
            Some(options.window)
        );

        // A chain as long as MAX_OWNER_CHAIN is followed, a longer one is not.
        let depth = MAX_OWNER_CHAIN as isize;
        let chain = |w: WindowId| (w.0 < 0x100 + depth + 1).then_some(WindowId(w.0 + 1));
        let top = WindowId(0x100 + depth);
        assert!(owned_through(WindowId(0x100), top, chain));
        assert!(!owned_through(WindowId(0xff), top, chain));
        // A chain Windows reports in a loop ends.
        let looped = |w: WindowId| Some(WindowId(if w.0 == 1 { 2 } else { 1 }));
        assert!(!owned_through(WindowId(1), WindowId(3), looped));
        assert!(owned_through(WindowId(1), WindowId(2), looped));
    }

    #[test]
    fn a_window_listed_itself_is_no_entry_content() {
        // The largest owned window asks for a taskbar button of its own: it is listed itself,
        // and the main window without one is the entry's content.
        let floating = OwnedWindow {
            listed: true,
            ..owned(0x20, 1200 * 900)
        };
        let main = owned(0x30, 800 * 600);
        assert_eq!(
            entry_content([floating, main], false, None),
            Some(main.window)
        );
        assert_eq!(
            entry_content([floating, main], true, Some(floating)),
            Some(main.window)
        );
        // Nothing else: the entry is left out, and the app is listed once, as that window.
        assert_eq!(entry_content([floating], false, None), None);
    }

    #[test]
    fn empty_sizes() {
        assert!(is_empty_size(0, 0));
        // A legacy taskbar window as wide as its form and 0 high.
        assert!(is_empty_size(800, 0));
        assert!(is_empty_size(0, 600));
        assert!(is_empty_size(-5, 10));
        assert!(!is_empty_size(1, 1));
    }

    #[test]
    fn the_listed_entry_of_an_owned_window() {
        // 0x10: empty taskbar window. 0x20: main window owned by it, with WS_EX_APPWINDOW.
        // 0x30: a dialog owned by 0x20. 0x40: a dialog owned by 0x50, a main window owned by
        // 0x10 without WS_EX_APPWINDOW. 0x60: a plain window.
        let tree = [(0x20, 0x10), (0x30, 0x20), (0x40, 0x50), (0x50, 0x10)];
        let facts = |w: isize| WindowFacts {
            owned: tree.iter().any(|(window, _)| *window == w),
            ..window(if w == 0x20 { WS_EX_APPWINDOW } else { 0 })
        };
        let entry = |w| {
            listed_entry_of(
                WindowId(w),
                |at| is_switcher_window(&facts(at.0)),
                owners(&tree),
            )
        };
        assert_eq!(entry(0x30), Some(WindowId(0x20)));
        assert_eq!(entry(0x20), Some(WindowId(0x20)));
        assert_eq!(entry(0x40), Some(WindowId(0x10)));
        assert_eq!(entry(0x60), Some(WindowId(0x60)));
        // A chain Windows reports in a loop ends, with nothing listed.
        let looped = |w: WindowId| Some(WindowId(if w.0 == 1 { 2 } else { 1 }));
        assert_eq!(listed_entry_of(WindowId(1), |_| false, looped), None);
    }

    #[test]
    fn the_listed_entry_is_a_window_the_switcher_lists() {
        // Where the walk used to stop at a window the list does not have: the first window
        // with WS_EX_APPWINDOW or no owner, whatever else the switcher rule says of it.
        let cases: [(&str, WindowFacts); 6] = [
            ("an unowned tool window", window(WS_EX_TOOLWINDOW)),
            (
                "an unowned window that cannot be activated",
                window(WS_EX_NOACTIVATE),
            ),
            (
                "a cloaked window",
                WindowFacts {
                    cloaked: true,
                    ..window(0)
                },
            ),
            (
                "an untitled window",
                WindowFacts {
                    titled: false,
                    ..window(0)
                },
            ),
            (
                "the shell's desktop",
                WindowFacts {
                    shell_desktop: true,
                    ..window(0)
                },
            ),
            (
                "a hidden window with WS_EX_APPWINDOW",
                WindowFacts {
                    visible: false,
                    ..window(WS_EX_APPWINDOW)
                },
            ),
        ];
        let dialog = WindowFacts {
            owned: true,
            ..window(0)
        };
        for (name, facts) in cases {
            // The window itself: no entry.
            let entry = listed_entry_of(WindowId(0x10), |_| is_switcher_window(&facts), |_| None);
            assert_eq!(entry, None, "{name}");
            // A dialog it owns: no entry either.
            let entry = listed_entry_of(
                WindowId(0x20),
                |at| is_switcher_window(if at.0 == 0x20 { &dialog } else { &facts }),
                owners(&[(0x20, 0x10)]),
            );
            assert_eq!(entry, None, "a dialog of {name}");
        }
        // An owned window with WS_EX_APPWINDOW that is hidden used to end the walk; the listed
        // window that owns it is the entry.
        let hidden = WindowFacts {
            visible: false,
            ..dialog
        };
        let hidden = WindowFacts {
            ex_style: WS_EX_APPWINDOW,
            ..hidden
        };
        let plain = window(0);
        let entry = listed_entry_of(
            WindowId(0x20),
            |at| is_switcher_window(if at.0 == 0x20 { &hidden } else { &plain }),
            owners(&[(0x20, 0x10)]),
        );
        assert_eq!(entry, Some(WindowId(0x10)));
        // An entry with no area that shows nothing is not listed (`listed` says so on Windows),
        // and with nothing listed above it there is no entry.
        assert_eq!(
            listed_entry_of(WindowId(0x20), |_| false, owners(&[(0x20, 0x10)])),
            None
        );
    }

    #[test]
    fn a_rect_stays_on_the_monitor_without_the_invisible_borders() {
        // On a 1920 x 1080 monitor whose work area has the taskbar: borders of 7 left, right
        // and below.
        let mut layout = placed(TargetRect::new(100, 100, 800, 600));
        layout.work_area = layout.monitor;
        let fitted = layout.fit_to_aspect(16, 9).unwrap();
        // The borders reach past the monitor, the frame does not.
        assert!(fitted.y + fitted.height > 1080);
        assert!(layout.stays_on_monitor(&fitted));
        assert!(layout.stays_on_monitor(&layout.outer));
        // On the monitor to the right, or across the edge: no.
        assert!(!layout.stays_on_monitor(&TargetRect::new(1920, 0, 800, 600)));
        assert!(!layout.stays_on_monitor(&TargetRect::new(1500, 0, 800, 600)));
        assert!(!layout.stays_on_monitor(&TargetRect::new(-10, 0, 800, 600)));
        // No height left once the borders are off (7 below, none above): no.
        assert!(!layout.stays_on_monitor(&TargetRect::new(100, 100, 800, 7)));
        assert!(layout.stays_on_monitor(&TargetRect::new(100, 100, 800, 8)));
        // No width left (7 each side): no.
        assert!(!layout.stays_on_monitor(&TargetRect::new(100, 100, 14, 300)));
    }

    #[test]
    fn an_entry_with_no_area_and_nothing_shown_is_a_placeholder() {
        assert_eq!(entry_content([], false, None), None);
        let hidden = OwnedWindow {
            shown: false,
            ..owned(0x20, 640 * 480)
        };
        assert_eq!(entry_content([hidden, owned(0x30, 0)], false, None), None);
    }

    #[test]
    fn versions() {
        assert_eq!(format_version(10, 0, 26200), "10.0.26200");
    }

    /// The functions on a real Windows computer. A test run has no say over the desktop it runs
    /// on (often none at all: a service's or an SSH session), so these check what holds
    /// everywhere and print what they read; `examples/desktop.rs` shows the real thing.
    #[cfg(windows)]
    mod on_windows {
        use super::super::*;

        #[test]
        fn os_version_is_three_numbers() {
            let version = os_version();
            println!("os_version {version}");
            let parts: Vec<u32> = version.split('.').map(|p| p.parse().unwrap()).collect();
            assert_eq!(parts.len(), 3, "{version}");
            assert!(parts[0] >= 10 && parts[2] >= 10240, "{version}");
        }

        #[test]
        fn session_state_agrees_with_the_foreground() {
            let state = session_state();
            let foreground = foreground_app();
            println!("session_state {state:?}, foreground {foreground:?}");
            if state == SessionState::Detached {
                assert_eq!(foreground, None);
                assert!(running_apps().is_empty());
                assert_eq!(focused_layout_id(), None);
                assert_eq!(focused_layout(), None);
            }
        }

        #[test]
        fn focused_layout_matches_its_id() {
            let (id, layout) = (focused_layout_id(), focused_layout());
            println!("focused_layout_id {id:?}");
            match layout {
                Some(info) => {
                    println!(
                        "focused_layout {} {:?} {:?} {:?}, {} labels",
                        info.id,
                        info.name,
                        info.short,
                        info.locale,
                        info.labels.len()
                    );
                    assert_eq!(info.id.len(), 8, "{}", info.id);
                    assert!(info.id.chars().all(|c| c.is_ascii_hexdigit()));
                    assert!(!info.name.is_empty());
                    assert!(!info.labels.is_empty());
                }
                // No foreground window; the id can only have appeared in between.
                None => println!("focused_layout None"),
            }
        }

        #[test]
        fn running_apps_are_listable_windows() {
            let apps = running_apps();
            println!("running_apps {}", apps.len());
            for app in &apps {
                println!("  {app:?}");
                assert!(!app.title.is_empty());
                assert_ne!(app.pid, 0);
            }
        }

        #[test]
        fn window_bounds_of_listed_windows() {
            for app in running_apps() {
                let bounds = window_bounds(app.content);
                // The outer rectangle too, to tell a window that has no area now from one
                // that has one but no frame DWM draws.
                let outer = sys::desktop::window_rect(app.content);
                println!("  {:?} {bounds:?} outer {outer:?}", app.title);
                if let Some(bounds) = bounds.filter(|b| !b.minimized) {
                    assert_eq!(bounds.client.clipped_to(&bounds.frame), bounds.client);
                    // A listed window may have no area by now (see running_apps): it is
                    // reported as it is, with no target and nothing in it.
                    if !bounds.frame.is_valid() {
                        println!("    no area now: {:?}", app.title);
                        assert_eq!(bounds.target(), None, "{:?}", app.title);
                        assert!(!bounds.client.is_valid(), "{:?}", app.title);
                    }
                }
            }
            assert_eq!(window_bounds(WindowId(0)), None);
            assert_eq!(window_bounds(no_window()), None);
        }

        #[test]
        fn window_layout_of_listed_windows() {
            for app in running_apps() {
                let layout = window_layout(app.content);
                println!("  {:?} {layout:?}", app.title);
                let Some(layout) = layout else { continue };
                assert!(layout.work_area.is_valid(), "{:?}", app.title);
                assert_eq!(layout.minimized, app.minimized, "{:?}", app.title);
                if !layout.minimized {
                    // The visible frame lies inside the outer rectangle.
                    assert_eq!(
                        layout.frame.clipped_to(&layout.outer),
                        layout.frame,
                        "{:?}",
                        app.title
                    );
                }
                assert_eq!(layout.own_process, app.pid == std::process::id());
            }
            assert_eq!(window_layout(WindowId(0)), None);
            assert_eq!(window_layout(no_window()), None);
        }

        #[test]
        fn placement_refuses_a_window_that_does_not_exist() {
            let rect = TargetRect::new(0, 0, 640, 480);
            assert!(!restore_window(WindowId(0)));
            assert!(!set_window_rect(WindowId(0), rect));
            assert!(!restore_window(no_window()));
            assert!(!set_window_rect(no_window(), rect));
        }

        /// A value that names no window now, as Windows itself says (`IsWindow`), rather than
        /// by a guess at which values handles take.
        fn no_window() -> WindowId {
            (0..4096)
                .map(|n| WindowId(0x7fff_0000 + n))
                .find(|window| !sys::desktop::is_window(*window))
                .expect("some value in 4096 names no window")
        }

        #[test]
        fn activate_refuses_a_window_that_does_not_exist() {
            assert!(!activate(WindowId(0)));
            // Window handles are even; an odd value names none.
            assert!(!activate(WindowId(0x7fff_fff1)));
        }
    }
}
