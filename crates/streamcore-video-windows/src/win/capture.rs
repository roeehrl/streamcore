//! `CaptureBackend` over Windows Graphics Capture (design doc 4.2): a monitor, or one window,
//! captured into BGRA textures on the stream's D3D11 device (the encoder's adapter).
//!
//! `open` and `start` run on the executor; `start` creates the frame pool with `Create`, which
//! binds `FrameArrived` to the calling thread's `DispatcherQueue`, so every frame arrives on the
//! executor thread while it pumps messages, outside a drain, and `CaptureEvents::frame` drains
//! inline (admission, convert, submit with no hop). The handler takes the newest frame, releases
//! older ones it finds queued (counted as pool backlog), and leases the frame to Rust until
//! `release`: WGC cannot reuse its buffer meanwhile, so the pool is sized for the latest slot plus
//! the permits in flight plus one buffer for WGC to write.
//!
//! **A window target** (`CaptureTarget::Window`) names its window by native id
//! ([`crate::window::handle_from_native_id`]) and runs the same path with a capture item made
//! for the window:
//!
//! - The picture is the window as DWM draws it (its frame and client area, the rectangle
//!   `DWMWA_EXTENDED_FRAME_BOUNDS` reports), upright, without the windows in front of it. Other
//!   top-level windows of the same app (menus, tooltips, dialogs) are not part of it.
//! - A size change arrives as frames whose content size differs from the pool's. The capture
//!   adopts the new size once it has held for `WINDOW_RESIZE_SETTLE_NS`: the pool is recreated
//!   and `CaptureEvents::layout_changed` reports the window's layout, once per resize however
//!   many sizes a drag went through. Until then frames are delivered from the old buffers (a
//!   window that grew shows the part that fits them). A `DispatcherQueueTimer` on the executor
//!   thread adopts the size when no further frame arrives, so a one-step resize (maximize, snap)
//!   waits the settle time and no longer. A display's mode change is adopted at once, as
//!   before. The decisions are `crate::window::SizeTracker`'s. A move alone produces no frame
//!   and no event: a host that maps input reads the window's bounds itself.
//! - The window closing raises the item's `Closed`, reported as `SourceGone::Closed`, once. A
//!   window that closed before `start` subscribed to `Closed` is found by asking again right
//!   after subscribing, and reported the same way after the start's result.
//! - Frames that arrive while the window is minimized are dropped, so the stream keeps its last
//!   picture, as on an idle screen, and frames resume when the window is restored.
//! - A window that is minimized when the capture opens may have no size: its pool then holds a
//!   1 x 1 placeholder, the first frame that carries a size only sizes the pool, and delivery
//!   starts with the next one.
//! - A region of a window is not offered: `CaptureTarget::Region` names a display.
//!
//! **A display that WGC cannot capture** moves to the next method (Desktop Duplication, then
//! GDI: [`crate::capture_fallback`]), captured on a thread of its own ([`super::fallback`]):
//!
//! - WGC is not supported (`GraphicsCaptureSession::IsSupported` is false), or the display's
//!   capture item cannot be made: `open` succeeds and `start` starts the next method.
//! - The session fails to start (the frame pool, the session or `StartCapture`): the next
//!   method, from `start`, which answers with that method's result.
//! - The session starts and no frame arrives in `capture_fallback::WGC_FIRST_FRAME_NS`: a
//!   one-shot `DispatcherQueueTimer` on the executor stops the session and starts the next
//!   method. If none starts, the source is reported gone (`SourceGone::Unavailable`).
//!
//! The thread is started without waiting for it: it opens its method and answers the start's
//! `op_done` itself (`fallback::spawn`), so the executor goes on meanwhile. Where WGC delivered
//! no frame or failed to start for a reason that passes (`capture_fallback::retries_later`), a
//! one-shot timer on the executor tries it again after `capture_fallback::FIRST_RETRY_LATER`,
//! then at doubling intervals up to `MAX_RETRY_LATER`, while the thread keeps the picture coming.
//! The new session's frames are watched as the first one's were; its first frame stops the
//! thread (`Control::hand_over`, which waits out a frame the thread is delivering at that moment)
//! and is delivered, and WGC captures the display from then on. A session that again delivers
//! nothing is stopped by the watch and the thread goes on. A WGC that is not supported or not
//! available is not tried again. A display whose monitor is gone when the capture opens is
//! `SourceGone`, and a start on a thread without a `DispatcherQueue` is `Unsupported`, never a
//! reason for another method.
//!
//! A lost device is never answered with another method. Which method a capture uses, and why
//! it passed the others over, is `last_in_effect` (`capture_fallback::CaptureInEffect`), with a
//! note. A window has WGC only: where WGC is not supported, `open` answers `Unsupported`.

use super::fallback::{self, Control, OnOpen};
use super::surfaces::{Entry, Hold, Surfaces};
use super::sys::com::{TimerPeriod, now_ns};
use super::sys::d3d;
use super::sys::d3d::{
    Gpu, OutputDesc, capture_item_for_monitor, enumerate_adapters, monitor_rect_now,
    texture_from_surface, texture_size,
};
use super::sys::hwnd;
use crate::capture_fallback::{
    AfterFailure, CaptureChoice, CaptureInEffect, CaptureMethod, CaptureSkip, FirstFrame,
    InjectedWgcFailure, InjectedWgcKind, PassedOver, after_failure, first_frame, order,
    retries_later, retry_later_delay, skip_for, window_allowed,
};
use crate::clock::hundred_ns_to_ns;
use crate::trace::Recorder;
use crate::window::{
    SizeTracker, TimerDecision, WINDOW_RESIZE_SETTLE_NS, handle_from_native_id, image_size,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use streamcore_video::{
    CaptureBackend, CaptureCaps, CaptureEvents, CaptureId, CaptureSpec, CaptureTarget,
    CaptureTargetKind, CaptureUpdate, ColorPrimaries, ColorTags, CursorMode, DisplayLayout,
    DisplayRotation, FrameStatus, GpuFence, MediaError, OpToken, PixelFormat, Rotation,
    SerialQueue, SourceCatalog, SourceGone, SurfaceId, SurfaceInfo, SurfaceKind, TransferFunction,
    YCbCrMatrix,
};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::System::{DispatcherQueue, DispatcherQueueTimer};
use windows::core::{HSTRING, IInspectable, h};

/// `RPC_E_WRONG_THREAD`: WGC was asked to start on a thread without a `DispatcherQueue`.
const RPC_E_WRONG_THREAD: u32 = 0x8001_010E;
/// `E_FAIL`, for a WGC call that failed without an `HRESULT` of its own.
const E_FAIL: u32 = 0x8000_4005;

/// What WGC delivers for an SDR desktop: sRGB-encoded BGRA.
pub const SDR_DESKTOP: ColorTags = ColorTags {
    primaries: ColorPrimaries::Bt709,
    transfer: TransferFunction::Srgb,
    matrix: YCbCrMatrix::Identity,
    full_range: true,
};

struct Running {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: Option<i64>,
    /// A window capture's settle timer and its `Tick` registration: one-shot, on the executor
    /// thread's `DispatcherQueue`, so it fires there like `FrameArrived`.
    settle: Option<(DispatcherQueueTimer, i64)>,
    /// A display capture's first-frame watch: one-shot, like `settle`.
    watch: Option<(DispatcherQueueTimer, i64)>,
    /// When the session started (`now_ns`).
    started_ns: u64,
    /// Test hook (`InjectedWgcKind::NoFrames`): every frame is dropped unseen.
    drop_frames: bool,
    /// The 1 ms timer period, held while this capture runs (dropped with `Running`).
    _timer: Option<TimerPeriod>,
}

/// The later try at WGC for a display a thread captures: a one-shot timer on the executor
/// thread's `DispatcherQueue` and its `Tick` registration, and the tries that failed so far.
struct WgcRetry {
    timer: DispatcherQueueTimer,
    tick: i64,
    tries: u32,
}

impl WgcRetry {
    fn cancel(self) {
        let _ = self.timer.Stop();
        let _ = self.timer.RemoveTick(self.tick);
    }
}

/// A display captured on a thread with a method after WGC.
struct ThreadRun {
    control: Arc<Control>,
    /// The 1 ms timer period, held while this capture runs.
    _timer: Option<TimerPeriod>,
}

/// Notes for the report, shared with capture threads.
#[derive(Default)]
pub struct Notes(Mutex<Vec<String>>);

impl Notes {
    fn lock(&self) -> MutexGuard<'_, Vec<String>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn note(&self, note: String) {
        self.lock().push(note);
    }

    /// A note, unless the same one was already made (a failure retried every frame).
    pub fn note_once(&self, note: String) {
        let mut notes = self.lock();
        if !notes.contains(&note) {
            notes.push(note);
        }
    }

    pub fn all(&self) -> Vec<String> {
        self.lock().clone()
    }
}

/// What a capture shows.
#[derive(Clone, Copy)]
enum Source {
    /// A display, by its index in `WgcCapture::outputs`.
    Display(u32),
    /// A window, by its handle value.
    Window(isize),
}

struct Capture {
    spec: CaptureSpec,
    source: Source,
    events: Arc<dyn CaptureEvents>,
    /// WGC's capture item; `None` for a display WGC was passed over for (`wgc_skip`).
    item: Option<GraphicsCaptureItem>,
    /// Why WGC was passed over when the capture opened.
    wgc_skip: Option<CaptureSkip>,
    /// The frame pool's size and when it adopts a new one.
    sizes: SizeTracker,
    /// `source_gone` was reported: it is reported once, whoever notices first.
    gone_reported: bool,
    /// WGC delivered a frame.
    first_frame: bool,
    running: Option<Running>,
    /// The capture thread, when a later method captures the display. While it runs, `running`
    /// is a later try at WGC.
    thread: Option<ThreadRun>,
    /// The later try at WGC, while the thread captures.
    retry: Option<WgcRetry>,
    in_effect: Arc<Mutex<CaptureInEffect>>,
}

/// What a capture did about its source's size, for a report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SizeCounts {
    /// Times the frame pool was given buffers of a new size (each reported as a layout).
    pub pool_resizes: u64,
    /// Frames delivered from the old buffers while a new size was settling.
    pub frames_while_settling: u64,
    /// Frames dropped because the window was minimized.
    pub frames_minimized: u64,
    /// Frames dropped before the pool had its first real size.
    pub frames_unsized: u64,
    /// How long after the last pool resize the next frame arrived, in ns; `None` when none has.
    pub frame_after_resize_ns: Option<u64>,
}

#[derive(Default)]
struct SizeLog {
    counts: SizeCounts,
    /// When the pool was last resized, until the next frame arrives.
    resized_at: Option<u64>,
}

#[derive(Default)]
struct State {
    next: CaptureId,
    captures: HashMap<CaptureId, Capture>,
}

pub struct WgcCapture {
    gpu: Arc<Gpu>,
    surfaces: Arc<Surfaces>,
    recorder: Option<Arc<Recorder>>,
    /// Hold the 1 ms timer period while a capture runs (`TimerPeriod`).
    timer_period: bool,
    outputs: Vec<OutputDesc>,
    state: Mutex<State>,
    me: Weak<WgcCapture>,
    /// Notes for the report (border or cursor settings the OS refused, the capture method).
    notes: Arc<Notes>,
    sizes: Mutex<SizeLog>,
    /// The methods a display may use (`set_capture_choice`).
    choice: Mutex<CaptureChoice>,
    /// A failure injected into WGC (`inject_wgc_failure`).
    injected: Mutex<Option<InjectedWgcFailure>>,
    /// What the capture started last uses.
    last: Mutex<Option<Arc<Mutex<CaptureInEffect>>>>,
    /// Capture threads, joined only by `wait_threads`.
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn hresult(e: &windows::core::Error) -> u32 {
    e.code().0 as u32
}

/// Whether this Windows has WGC (`GraphicsCaptureSession::IsSupported`).
fn wgc_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// The `SurfaceInfo` of a captured BGRA frame of `size` on the device of `luid`.
pub(super) fn capture_info(
    id: SurfaceId,
    luid: u64,
    size: (u32, u32),
    capture_ns: u64,
    present_ns: Option<u64>,
) -> SurfaceInfo {
    SurfaceInfo {
        id,
        kind: SurfaceKind::D3d11Texture { adapter_luid: luid },
        format: PixelFormat::Bgra,
        width: size.0,
        height: size.1,
        color: SDR_DESKTOP,
        capture_ns,
        source_present_ns: present_ns,
        dirty: None,
        rotation: Rotation::None,
        fence: GpuFence::None,
    }
}

fn size_int(size: (i32, i32)) -> SizeInt32 {
    SizeInt32 {
        Width: size.0,
        Height: size.1,
    }
}

/// Starts (or restarts) a one-shot settle timer to fire after `after_ns`.
fn arm(timer: &DispatcherQueueTimer, after_ns: u64) {
    let _ = timer.SetInterval(TimeSpan {
        Duration: i64::try_from(after_ns / 100).unwrap_or(i64::MAX).max(1),
    });
    let _ = timer.Start();
}

fn layout_of(display: u32, o: &OutputDesc, size: Option<SizeInt32>) -> DisplayLayout {
    let (w, h) = size.map_or(
        (
            (o.desktop[2] - o.desktop[0]).max(0) as u32,
            (o.desktop[3] - o.desktop[1]).max(0) as u32,
        ),
        |s| (s.Width.max(0) as u32, s.Height.max(0) as u32),
    );
    DisplayLayout {
        display_id: display,
        pixel_width: w,
        pixel_height: h,
        scale: o.dpi.map_or(1.0, |dpi| f64::from(dpi) / 96.0),
        origin_x: o.desktop[0],
        origin_y: o.desktop[1],
        rotation: match o.rotation_deg {
            90 => DisplayRotation::Rotate90,
            180 => DisplayRotation::Rotate180,
            270 => DisplayRotation::Rotate270,
            _ => DisplayRotation::Identity,
        },
    }
}

/// A display's refresh interval in ns, read now from its active display path (the current
/// mode's exact rate: 59.94 Hz is 16 683 350 ns, not 1/59). For `StreamPlan::refresh_interval_ns`,
/// and for `StreamController::set_refresh_interval` after a mode change (`WM_DISPLAYCHANGE`).
/// `None` when the path or its rate cannot be read: the stream then uses its target interval.
pub fn refresh_interval_ns(output: &OutputDesc) -> Option<u64> {
    let ((num, den), _) = d3d::display_path(&output.device_name)?;
    crate::clock::interval_from_rational(num, den)
}

/// Whether this Windows has `GraphicsCaptureSession`'s property `name` (the capture border
/// switch came with Windows 11, the cursor switch with Windows 10 2004).
fn session_has(name: &HSTRING) -> bool {
    ApiInformation::IsPropertyPresent(h!("Windows.Graphics.Capture.GraphicsCaptureSession"), name)
        .unwrap_or(false)
}

impl WgcCapture {
    pub fn new(
        gpu: Arc<Gpu>,
        surfaces: Arc<Surfaces>,
        recorder: Option<Arc<Recorder>>,
        timer_period: bool,
    ) -> Result<Arc<Self>, String> {
        let outputs = enumerate_adapters()
            .map_err(|e| format!("enumerate adapters: {e}"))?
            .into_iter()
            .flat_map(|a| a.outputs)
            .collect();
        Ok(Arc::new_cyclic(|me| Self {
            gpu,
            surfaces,
            recorder,
            timer_period,
            outputs,
            state: Mutex::new(State::default()),
            me: me.clone(),
            notes: Arc::default(),
            sizes: Mutex::new(SizeLog::default()),
            choice: Mutex::default(),
            injected: Mutex::default(),
            last: Mutex::default(),
            threads: Mutex::default(),
        }))
    }

    /// Which methods a display may use: WGC and then its fallbacks (the default), or one
    /// method only (the bench's `--capture`). Applies to captures opened afterwards.
    pub fn set_capture_choice(&self, choice: CaptureChoice) {
        *guard(&self.choice) = choice;
    }

    fn choice(&self) -> CaptureChoice {
        *guard(&self.choice)
    }

    /// Test hook (the bench's `--fail-wgc`): WGC display and window sessions started afterwards
    /// (every one, or the first `starts`) fail to start with an `HRESULT`, or start and deliver
    /// nothing, so the fallbacks, and the later try at WGC, can be exercised where WGC works.
    pub fn inject_wgc_failure(&self, failure: Option<InjectedWgcFailure>) {
        *guard(&self.injected) = failure;
    }

    /// The failure injected into the WGC session starting now, if any (one start used up).
    fn take_injected(&self) -> Option<InjectedWgcKind> {
        let mut injected = guard(&self.injected);
        let failure = injected.as_mut()?;
        match &mut failure.starts {
            None => Some(failure.kind),
            Some(0) => None,
            Some(left) => {
                *left -= 1;
                Some(failure.kind)
            }
        }
    }

    /// What the capture started last uses: the method, and the ones passed over with why.
    /// `None` before any capture started. A host shows a fallback (`CaptureInEffect::method`
    /// other than WGC) as it likes.
    pub fn last_in_effect(&self) -> Option<CaptureInEffect> {
        guard(&self.last).as_ref().map(|e| guard(e).clone())
    }

    /// What each open capture uses.
    pub fn in_effect(&self) -> Vec<(CaptureId, CaptureInEffect)> {
        self.lock()
            .captures
            .iter()
            .map(|(id, c)| (*id, guard(&c.in_effect).clone()))
            .collect()
    }

    /// Waits up to `timeout` for the capture threads of stopped captures to end (they end
    /// within `capture_fallback::ACQUIRE_SLICE_MS` of their stop). True when all have. Never
    /// call it on the executor.
    pub fn wait_threads(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let mut threads = guard(&self.threads);
            threads.retain(|t| !t.is_finished());
            if threads.is_empty() {
                return true;
            }
            drop(threads);
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn note(&self, note: String) {
        self.notes.note(note);
    }

    /// A note, unless the same one was already made (a failure retried every frame).
    fn note_once(&self, note: String) {
        self.notes.note_once(note);
    }

    pub fn notes(&self) -> Vec<String> {
        self.notes.all()
    }

    /// What the captures did about their sources' sizes so far.
    pub fn size_counts(&self) -> SizeCounts {
        self.size_log().counts
    }

    fn size_log(&self) -> MutexGuard<'_, SizeLog> {
        self.sizes.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether `source` is a window that no longer exists.
    fn window_gone(source: Source) -> bool {
        matches!(source, Source::Window(handle) if !hwnd::exists(handle))
    }

    /// Capture surfaces Rust still holds (0 after a clean stop).
    pub fn leased(&self) -> usize {
        self.surfaces.len()
    }

    /// The output a source is shown on, with its index: the display itself, or the display
    /// most of the window is on. `None` for a display that is not listed, and for a window on a
    /// display that was attached after this backend was created.
    fn output_of(&self, source: Source) -> Option<(u32, &OutputDesc)> {
        match source {
            Source::Display(display) => self.outputs.get(display as usize).map(|o| (display, o)),
            Source::Window(handle) => {
                let monitor = hwnd::monitor(handle);
                self.outputs
                    .iter()
                    .enumerate()
                    .find(|(_, o)| o.hmonitor == monitor)
                    .map(|(i, o)| (i as u32, o))
            }
        }
    }

    /// The layout reported when a source changes size. A display's is its own. A window's is
    /// the window's: `size` pixels at the origin of its frame in desktop pixels, upright, with
    /// the scale and `display_id` of the display most of it is on (display 0 and scale 1 when
    /// that display is not listed).
    fn layout_for(&self, source: Source, size: SizeInt32) -> Option<DisplayLayout> {
        let output = self.output_of(source);
        match source {
            Source::Display(_) => output.map(|(display, o)| layout_of(display, o, Some(size))),
            Source::Window(handle) => {
                let origin = hwnd::frame_bounds(handle).map_or((0, 0), |b| (b[0], b[1]));
                Some(DisplayLayout {
                    display_id: output.map_or(0, |(display, _)| display),
                    pixel_width: size.Width.max(0) as u32,
                    pixel_height: size.Height.max(0) as u32,
                    scale: output
                        .and_then(|(_, o)| o.dpi)
                        .map_or(1.0, |dpi| f64::from(dpi) / 96.0),
                    origin_x: origin.0,
                    origin_y: origin.1,
                    rotation: DisplayRotation::Identity,
                })
            }
        }
    }

    /// The session's `MinUpdateInterval` (100 ns units) for a stream minimum of `min_ns` on
    /// `source`'s display: see [`crate::clock::capture_min_interval_ns`].
    fn session_min_interval(&self, source: Source, min_ns: u64) -> i64 {
        let refresh = self
            .output_of(source)
            .and_then(|(_, o)| refresh_interval_ns(o));
        let ns = crate::clock::capture_min_interval_ns(min_ns, refresh);
        i64::try_from(ns / 100).unwrap_or(i64::MAX)
    }

    /// Starts a capture: with WGC, or with the next method where WGC was passed over at `open`
    /// or fails to start for a display. `None` when the capture thread answers `op` itself.
    fn start_capture(&self, id: CaptureId, op: OpToken) -> Option<Result<(), MediaError>> {
        let (has_item, wgc_skip, source) = {
            let state = self.lock();
            let Some(cap) = state.captures.get(&id) else {
                return Some(Err(MediaError::InvalidSettings));
            };
            if cap.running.is_some() || cap.thread.is_some() {
                return Some(Err(MediaError::InvalidSettings));
            }
            (cap.item.is_some(), cap.wgc_skip, cap.source)
        };
        let on_thread = |skip| match self.start_thread(id, skip, Some(op)) {
            Ok(()) => None,
            Err(e) => Some(Err(e)),
        };
        if !has_item {
            return match wgc_skip {
                Some(skip) => on_thread(skip),
                None => Some(Err(MediaError::Internal)),
            };
        }
        let Err((error, code)) = self.start_wgc(id) else {
            return Some(Ok(()));
        };
        // A window has WGC only; a start on a thread without a DispatcherQueue is the caller's
        // mistake, which another method would only hide.
        if matches!(source, Source::Window(_))
            || error == MediaError::SourceGone
            || code == RPC_E_WRONG_THREAD
        {
            return Some(Err(error));
        }
        let skip = skip_for(code);
        match after_failure(CaptureMethod::Wgc, skip, self.choice()) {
            AfterFailure::Next(skip) => on_thread(skip),
            AfterFailure::DeviceLost => Some(Err(MediaError::DeviceLost)),
            AfterFailure::Stop(_) => Some(Err(error)),
        }
    }

    /// Starts the capture with WGC. The error comes with the `HRESULT` it stands for.
    fn start_wgc(&self, id: CaptureId) -> Result<(), (MediaError, u32)> {
        // `Create` needs a DispatcherQueue on this thread: the executor thread has one.
        if DispatcherQueue::GetForCurrentThread().is_err() {
            return Err((MediaError::Unsupported, RPC_E_WRONG_THREAD));
        }
        let injected = self.take_injected();
        if let Some(InjectedWgcKind::Start(code)) = injected {
            return Err((MediaError::Internal, code));
        }
        let (item, size, spec, source) = {
            let state = self.lock();
            let cap = state
                .captures
                .get(&id)
                .ok_or((MediaError::InvalidSettings, E_FAIL))?;
            let item = cap
                .item
                .clone()
                .ok_or((MediaError::InvalidSettings, E_FAIL))?;
            (
                item,
                size_int(cap.sizes.pool()),
                cap.spec.clone(),
                cap.source,
            )
        };
        let device = self
            .gpu
            .winrt_device()
            .map_err(|e| (MediaError::DeviceLost, hresult(&e)))?;
        let pool = Direct3D11CaptureFramePool::Create(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            i32::from(spec.queue_depth),
            size,
        )
        .map_err(|e| (MediaError::OutOfResources, hresult(&e)))?;
        let me = self.me.clone();
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                if let (Some(me), Some(pool)) = (me.upgrade(), pool.as_ref()) {
                    me.on_frame_arrived(id, pool, source);
                }
                Ok(())
            });
        let frame_token = match pool.FrameArrived(&handler) {
            Ok(t) => t,
            Err(e) => {
                let _ = pool.Close();
                return Err((MediaError::Internal, hresult(&e)));
            }
        };
        let me = self.me.clone();
        let closed = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            if let Some(me) = me.upgrade() {
                me.on_item_closed(id);
            }
            Ok(())
        });
        let closed_token = item.Closed(&closed).ok();
        // A window's sizes settle on a timer of this thread's queue (`on_settle_timer`); a
        // display's first frame is watched on another (`on_watch`).
        let (settle, watch) = match source {
            Source::Window(_) => (self.settle_timer(id), None),
            Source::Display(_) => (None, self.watch_timer(id)),
        };
        // A start that fails past this point unregisters and closes what it made. A window that
        // closed before `Closed` was subscribed raised it to no one: what fails on its dead
        // item is a source that is gone, not an internal error.
        let failed = |e: &windows::core::Error| {
            if Self::window_gone(source) {
                (MediaError::SourceGone, hresult(e))
            } else {
                (MediaError::Internal, hresult(e))
            }
        };
        let undo = |session: Option<&GraphicsCaptureSession>| {
            for (timer, tick) in settle.iter().chain(watch.iter()) {
                let _ = timer.Stop();
                let _ = timer.RemoveTick(*tick);
            }
            let _ = pool.RemoveFrameArrived(frame_token);
            if let Some(t) = closed_token {
                let _ = item.RemoveClosed(t);
            }
            if let Some(s) = session {
                let _ = s.Close();
            }
            let _ = pool.Close();
        };
        let session = match pool.CreateCaptureSession(&item) {
            Ok(s) => s,
            Err(e) => {
                undo(None);
                return Err(failed(&e));
            }
        };
        // The yellow capture border and the cursor are switched only where this Windows has
        // the switch; without it the border stays and the cursor is drawn, and a note says so.
        if !session_has(h!("IsBorderRequired")) {
            self.note("IsBorderRequired is not on this Windows: the capture border stays".into());
        } else if let Err(e) = session.SetIsBorderRequired(false) {
            self.note(format!("IsBorderRequired=false refused: {e}"));
        }
        if !session_has(h!("IsCursorCaptureEnabled")) {
            self.note("IsCursorCaptureEnabled is not on this Windows: the cursor is drawn".into());
        } else if let Err(e) =
            session.SetIsCursorCaptureEnabled(spec.cursor == CursorMode::Composited)
        {
            self.note(format!("IsCursorCaptureEnabled refused: {e}"));
        }
        if spec.min_interval_ns > 0
            && let Err(e) = session.SetMinUpdateInterval(TimeSpan {
                Duration: self.session_min_interval(source, spec.min_interval_ns),
            })
        {
            self.note(format!("MinUpdateInterval refused: {e}"));
        }
        if let Err(e) = session.StartCapture() {
            undo(Some(&session));
            return Err(failed(&e));
        }
        let started_ns = now_ns();
        if let Some((timer, _)) = &watch {
            arm(timer, crate::capture_fallback::WGC_FIRST_FRAME_NS);
        }
        let timer = self.timer_period.then(TimerPeriod::acquire);
        let running = Running {
            pool,
            session,
            frame_token,
            closed_token,
            settle,
            watch,
            started_ns,
            drop_frames: injected == Some(InjectedWgcKind::NoFrames),
            _timer: timer,
        };
        let mut state = self.lock();
        match state.captures.get_mut(&id) {
            Some(cap) => {
                cap.running = Some(running);
                cap.first_frame = false;
                // A later try at WGC is in effect only once it delivers (`on_frame_arrived`).
                if cap.thread.is_none() {
                    *guard(&cap.in_effect) = CaptureInEffect::new(CaptureMethod::Wgc);
                    *guard(&self.last) = Some(cap.in_effect.clone());
                }
            }
            None => {
                drop(state);
                stop_running(running, &item);
            }
        }
        Ok(())
    }

    /// Captures the display on a thread with the methods after WGC, which was passed over for
    /// `skip`, and arms the later try at WGC where `skip` allows one. Returns at once: the
    /// thread answers `op` once its method opened (or none did), or, without an `op` (after the
    /// first-frame watch), reports the source gone when none did. An error here is the start's,
    /// and nothing is answered for it.
    fn start_thread(
        &self,
        id: CaptureId,
        skip: CaptureSkip,
        op: Option<OpToken>,
    ) -> Result<(), MediaError> {
        let (events, spec, display, in_effect, size) = {
            let state = self.lock();
            let cap = state.captures.get(&id).ok_or(MediaError::InvalidSettings)?;
            let Source::Display(display) = cap.source else {
                return Err(MediaError::Unsupported);
            };
            let (w, h) = cap.sizes.pool();
            (
                cap.events.clone(),
                cap.spec.clone(),
                display,
                cap.in_effect.clone(),
                (w.max(0) as u32, h.max(0) as u32),
            )
        };
        let output = self
            .outputs
            .get(display as usize)
            .cloned()
            .ok_or(MediaError::SourceGone)?;
        let choice = self.choice();
        {
            let mut e = guard(&in_effect);
            *e = CaptureInEffect::new(CaptureMethod::Wgc);
            e.passed_over.push(PassedOver {
                method: CaptureMethod::Wgc,
                skip,
            });
        }
        let control = Control::new(
            spec.min_interval_ns,
            spec.cursor == CursorMode::Composited,
            size,
        )?;
        let layout_output = output.clone();
        let params = fallback::Params {
            id,
            hmonitor: output.hmonitor,
            refresh_ns: refresh_interval_ns(&output),
            size: (
                (output.desktop[2] - output.desktop[0]).max(0) as u32,
                (output.desktop[3] - output.desktop[1]).max(0) as u32,
            ),
            events: events.clone(),
            gpu: self.gpu.clone(),
            surfaces: self.surfaces.clone(),
            recorder: self.recorder.clone(),
            choice,
            methods: order(choice)
                .into_iter()
                .filter(|m| *m != CaptureMethod::Wgc)
                .collect(),
            in_effect: in_effect.clone(),
            notes: self.notes.clone(),
            gone: {
                let me = self.me.clone();
                Box::new(move |reason| {
                    if let Some(me) = me.upgrade() {
                        me.report_gone(id, reason);
                    }
                })
            },
            layout: Box::new(move |(w, h)| {
                Some(layout_of(
                    display,
                    &layout_output,
                    Some(size_int((
                        i32::try_from(w).unwrap_or(i32::MAX),
                        i32::try_from(h).unwrap_or(i32::MAX),
                    ))),
                ))
            }),
        };
        *guard(&self.last) = Some(in_effect);
        let me = self.me.clone();
        let opened_control = control.clone();
        let on_open: OnOpen = Box::new(move |opened| {
            let Err(error) = opened else {
                if let Some(op) = op {
                    events.op_done(op, None);
                }
                return;
            };
            // No method opened: the capture keeps no thread, so a later start can make one and
            // the later try at WGC has nothing to take back.
            if let Some(me) = me.upgrade() {
                me.thread_ended(id, &opened_control);
            }
            match op {
                Some(op) => events.op_done(op, Some(error)),
                None => {
                    if let Some(me) = me.upgrade() {
                        me.report_gone(id, SourceGone::Unavailable);
                    }
                }
            }
        });
        // The run is the capture's before the thread starts, so `on_open` finds it to clear.
        {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                return Ok(());
            };
            cap.thread = Some(ThreadRun {
                control: control.clone(),
                _timer: self.timer_period.then(TimerPeriod::acquire),
            });
        }
        let join = match fallback::spawn(params, control.clone(), on_open) {
            Ok(join) => join,
            Err(e) => {
                self.thread_ended(id, &control);
                return Err(e);
            }
        };
        guard(&self.threads).push(join);
        if retries_later(CaptureMethod::Wgc, skip) {
            self.retry_wgc_later(id, 0);
        }
        Ok(())
    }

    /// The capture's thread with `control` ended before it captured anything (no method opened,
    /// or it could not be started): the capture keeps no thread.
    fn thread_ended(&self, id: CaptureId, control: &Arc<Control>) {
        let mut state = self.lock();
        if let Some(cap) = state.captures.get_mut(&id)
            && cap
                .thread
                .as_ref()
                .is_some_and(|run| Arc::ptr_eq(&run.control, control))
        {
            cap.thread = None;
        }
    }

    /// Arms the later try at WGC for a display a thread captures, `retry_later_delay(tries)`
    /// from now; `tries`: the tries that failed so far.
    fn retry_wgc_later(&self, id: CaptureId, tries: u32) {
        let armed = {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                return;
            };
            cap.retry.as_mut().map(|r| {
                r.tries = tries;
                r.timer.clone()
            })
        };
        let timer = match armed {
            Some(timer) => timer,
            None => {
                let Some((timer, tick)) = self.one_shot(
                    id,
                    Self::on_wgc_retry,
                    "no later try at WGC",
                    "the method after it is kept",
                ) else {
                    return;
                };
                let retry = WgcRetry {
                    timer: timer.clone(),
                    tick,
                    tries,
                };
                match self.lock().captures.get_mut(&id) {
                    Some(cap) => cap.retry = Some(retry),
                    None => {
                        retry.cancel();
                        return;
                    }
                }
                timer
            }
        };
        let delay = retry_later_delay(tries);
        arm(&timer, u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX));
    }

    /// The later try at WGC is due, on the executor thread, while a thread captures the
    /// display: a new WGC session, watched for its first frame as the first one was. Its first
    /// frame takes the display back (`on_frame_arrived`); a session that delivers none is
    /// stopped again (`on_watch`).
    fn on_wgc_retry(&self, id: CaptureId) {
        let (tries, has_item, hmonitor) = {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                return;
            };
            let Some(retry) = &cap.retry else {
                return;
            };
            // No thread to take the display back from (its start failed), or the source was
            // reported gone: the try is dropped, never a session on a capture that has ended.
            if cap.thread.is_none() || cap.gone_reported {
                if let Some(retry) = cap.retry.take() {
                    retry.cancel();
                }
                return;
            }
            if cap.running.is_some() {
                return;
            }
            let Source::Display(display) = cap.source else {
                return;
            };
            (
                retry.tries,
                cap.item.is_some(),
                self.outputs.get(display as usize).map(|o| o.hmonitor),
            )
        };
        // A capture item that could not be made at `open` is made now.
        if !has_item {
            let made = hmonitor
                .ok_or(E_FAIL)
                .and_then(|h| capture_item_for_monitor(h).map_err(|e| hresult(&e)));
            match made {
                Ok(item) => {
                    if let Some(cap) = self.lock().captures.get_mut(&id) {
                        cap.item = Some(item);
                    }
                }
                Err(code) => return self.wgc_retry_failed(id, tries, skip_for(code)),
            }
        }
        if let Err((_, code)) = self.start_wgc(id) {
            self.wgc_retry_failed(id, tries, skip_for(code));
        }
    }

    /// A later try at WGC failed for `skip`: another, later still, where one may help.
    fn wgc_retry_failed(&self, id: CaptureId, tries: u32, skip: CaptureSkip) {
        self.note_once(format!(
            "capture: {} tried again: {}",
            CaptureMethod::Wgc.name(),
            skip.reason()
        ));
        if retries_later(CaptureMethod::Wgc, skip) {
            self.retry_wgc_later(id, tries.saturating_add(1));
        } else {
            let retry = self
                .lock()
                .captures
                .get_mut(&id)
                .and_then(|cap| cap.retry.take());
            if let Some(retry) = retry {
                retry.cancel();
            }
        }
    }

    /// WGC delivered its first frame while a thread captures the display: the thread stops
    /// telling the stream anything (waiting out a frame it is delivering), and WGC is the
    /// method in effect. Returns the size the stream last knew the display at from the thread.
    fn take_back(
        &self,
        run: ThreadRun,
        retry: Option<WgcRetry>,
        in_effect: &Arc<Mutex<CaptureInEffect>>,
    ) -> (u32, u32) {
        let told = run.control.hand_over();
        if let Some(retry) = retry {
            retry.cancel();
        }
        let from = {
            let mut e = guard(in_effect);
            let from = e.method;
            *e = CaptureInEffect::new(CaptureMethod::Wgc);
            from
        };
        *guard(&self.last) = Some(in_effect.clone());
        self.note(format!(
            "capture: {} again, after {}",
            CaptureMethod::Wgc.name(),
            from.name()
        ));
        told
    }

    /// A one-shot timer on the executor thread's `DispatcherQueue` whose tick runs `tick` for
    /// the capture. `None` when it cannot be made, with a note: `what`, and what follows.
    fn one_shot(
        &self,
        id: CaptureId,
        tick: fn(&Self, CaptureId),
        what: &str,
        follows: &str,
    ) -> Option<(DispatcherQueueTimer, i64)> {
        let me = self.me.clone();
        let handler = TypedEventHandler::<DispatcherQueueTimer, IInspectable>::new(move |_, _| {
            if let Some(me) = me.upgrade() {
                tick(&me, id);
            }
            Ok(())
        });
        let made = DispatcherQueue::GetForCurrentThread()
            .and_then(|queue| queue.CreateTimer())
            .and_then(|timer| {
                timer.SetIsRepeating(false)?;
                let token = timer.Tick(&handler)?;
                Ok((timer, token))
            });
        match made {
            Ok(timer) => Some(timer),
            Err(e) => {
                self.note(format!("{what} ({e}): {follows}"));
                None
            }
        }
    }

    /// A one-shot timer on the executor thread's `DispatcherQueue` whose tick runs `on_watch`:
    /// a display capture's first-frame watch. Without one, a WGC session that delivers nothing
    /// is not replaced, and a note says so.
    fn watch_timer(&self, id: CaptureId) -> Option<(DispatcherQueueTimer, i64)> {
        self.one_shot(
            id,
            Self::on_watch,
            "no first-frame watch",
            "WGC is kept even if it delivers nothing",
        )
    }

    /// A display capture's first-frame watch fired, on the executor thread: WGC has delivered
    /// a frame, or there is more time, or it delivered nothing and the next method takes over
    /// (or, for a later try at WGC, the thread goes on).
    fn on_watch(&self, id: CaptureId) {
        let (decision, timer, retrying) = {
            let state = self.lock();
            let Some(cap) = state.captures.get(&id) else {
                return;
            };
            let Some(running) = cap.running.as_ref() else {
                return;
            };
            (
                first_frame(cap.first_frame, now_ns().saturating_sub(running.started_ns)),
                running.watch.as_ref().map(|(timer, _)| timer.clone()),
                cap.thread
                    .is_some()
                    .then(|| cap.retry.as_ref().map_or(0, |r| r.tries)),
            )
        };
        match decision {
            FirstFrame::Arrived => {}
            FirstFrame::Wait(ns) => {
                if let Some(timer) = &timer {
                    arm(timer, ns);
                }
            }
            FirstFrame::NoFrames if let Some(tries) = retrying => {
                // The later try delivered nothing either: it stops, and the thread goes on.
                let stopped = {
                    let mut state = self.lock();
                    state
                        .captures
                        .get_mut(&id)
                        .and_then(|cap| Some((cap.running.take()?, cap.item.clone()?)))
                };
                if let Some((running, item)) = stopped {
                    stop_running(running, &item);
                }
                self.wgc_retry_failed(id, tries, CaptureSkip::NoFrames);
            }
            FirstFrame::NoFrames => {
                let skip = CaptureSkip::NoFrames;
                if !matches!(
                    after_failure(CaptureMethod::Wgc, skip, self.choice()),
                    AfterFailure::Next(_)
                ) {
                    self.note_once(format!(
                        "{}: {}, and no other method may be used",
                        CaptureMethod::Wgc.name(),
                        skip.reason()
                    ));
                    return;
                }
                // Stop the session (this tick's own timer included), then the next method.
                let stopped = {
                    let mut state = self.lock();
                    state
                        .captures
                        .get_mut(&id)
                        .and_then(|cap| Some((cap.running.take()?, cap.item.clone()?)))
                };
                let Some((running, item)) = stopped else {
                    return;
                };
                stop_running(running, &item);
                if let Err(e) = self.start_thread(id, skip, None) {
                    self.note(format!("capture: no method after WGC started ({e})"));
                    self.report_gone(id, SourceGone::Unavailable);
                }
            }
        }
    }

    /// A one-shot timer on the calling (executor) thread's `DispatcherQueue` whose tick runs
    /// `on_settle_timer`. Without one (it could not be made) a new size is adopted by the first
    /// frame that arrives after the settle time, and a note says so.
    fn settle_timer(&self, id: CaptureId) -> Option<(DispatcherQueueTimer, i64)> {
        self.one_shot(
            id,
            Self::on_settle_timer,
            "no settle timer",
            "a new window size waits for a frame",
        )
    }

    /// `FrameArrived`, on the executor thread (outside a drain).
    fn on_frame_arrived(&self, id: CaptureId, pool: &Direct3D11CaptureFramePool, source: Source) {
        let h1 = now_ns();
        let mut newest = None;
        let mut backlog = 0u64;
        while let Ok(frame) = pool.TryGetNextFrame() {
            if let Some(older) = newest.replace(frame) {
                let _ = older.Close();
                backlog += 1;
            }
        }
        let Some(frame) = newest else { return };
        let h0 = frame
            .SystemRelativeTime()
            .ok()
            .map(|t| hundred_ns_to_ns(t.Duration));
        let content = frame.ContentSize().ok().map(|c| (c.Width, c.Height));
        // Asked with no lock held; a display is never minimized.
        let minimized = matches!(source, Source::Window(handle) if hwnd::is_minimized(handle));
        let (events, buffers, decision, settling, unsized_pool, timer, handover) = {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                let _ = frame.Close();
                return;
            };
            if cap.running.as_ref().is_some_and(|r| r.drop_frames) {
                let _ = frame.Close();
                return;
            }
            cap.first_frame = true;
            // A later try at WGC delivered: it takes the display back from the thread.
            let handover = cap
                .thread
                .take()
                .map(|run| (run, cap.retry.take(), cap.in_effect.clone()));
            let before = cap.sizes.pool();
            let decision = cap.sizes.on_frame(content, minimized, h1);
            let timer = decision
                .arm_ns
                .and(cap.running.as_ref())
                .and_then(|r| r.settle.as_ref())
                .map(|(timer, _)| timer.clone());
            (
                cap.events.clone(),
                i32::from(cap.spec.queue_depth),
                decision,
                // Delivered from buffers of a size the source no longer has.
                decision.deliver && content.is_some_and(|c| c.0 > 0 && c.1 > 0 && c != before),
                !decision.deliver && !minimized,
                timer,
                handover,
            )
        };
        // No lock held: this waits out a frame the thread is delivering.
        let told = handover.map(|(run, retry, in_effect)| self.take_back(run, retry, &in_effect));
        {
            let mut log = self.size_log();
            if let Some(at) = log.resized_at.take() {
                log.counts.frame_after_resize_ns = Some(h1.saturating_sub(at));
            }
            log.counts.frames_while_settling += u64::from(settling && decision.resize.is_none());
            log.counts.frames_minimized += u64::from(minimized);
            log.counts.frames_unsized += u64::from(unsized_pool);
        }
        if let (Some(timer), Some(after_ns)) = (&timer, decision.arm_ns) {
            arm(timer, after_ns);
        }
        if !decision.deliver {
            // Minimized, or the pool still has its placeholder size: nothing to show. A frame
            // that gives the first real size sizes the pool, and the next one is delivered.
            let _ = frame.Close();
            if let Some(size) = decision.resize {
                self.resize_pool(id, pool, size, buffers, source, &events);
            }
            return;
        }
        let Ok(texture) = frame.Surface().and_then(|s| texture_from_surface(&s)) else {
            let _ = frame.Close();
            return;
        };
        // The image's size: a frame of a new size still comes in a buffer of the pool's old
        // size, with the image in its top-left part (clipped when it grew).
        let (width, height) = image_size(content, texture_size(&texture));
        let surface = self.surfaces.insert(Entry::Capture {
            texture,
            hold: Hold::Wgc(frame),
            read_until: 0,
            content: (width, height),
        });
        if let Some(r) = &self.recorder {
            r.captured(surface, h0, h1, backlog);
        }
        let info = capture_info(surface, self.gpu.luid, (width, height), h1, h0);
        // WGC took the display back at another size than the stream last knew from the thread
        // (a resize below reports its own).
        if told.is_some_and(|t| t != (width, height))
            && decision.resize.is_none()
            && let Some(layout) = self.layout_for(
                source,
                size_int((
                    i32::try_from(width).unwrap_or(i32::MAX),
                    i32::try_from(height).unwrap_or(i32::MAX),
                )),
            )
        {
            events.layout_changed(id, layout);
        }
        if backlog > 0 {
            // A leaf call: counts into `StatsSnapshot::capture_skipped`.
            events.skipped(id, None, u32::try_from(backlog).unwrap_or(u32::MAX));
        }
        // No lock held: this may drain the executor inline (convert and submit run now).
        events.frame(id, None, info, FrameStatus::Complete);
        if let Some(size) = decision.resize {
            self.resize_pool(id, pool, size, buffers, source, &events);
        }
    }

    /// A window capture's settle timer fired, on the executor thread (outside a drain): the
    /// size the last frames showed has held, or changed again and needs more time.
    fn on_settle_timer(&self, id: CaptureId) {
        let (decision, pool, timer, events, source, buffers) = {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                return;
            };
            let Some(running) = cap.running.as_ref() else {
                return;
            };
            let pool = running.pool.clone();
            let timer = running.settle.as_ref().map(|(timer, _)| timer.clone());
            (
                cap.sizes.on_timer(now_ns()),
                pool,
                timer,
                cap.events.clone(),
                cap.source,
                i32::from(cap.spec.queue_depth),
            )
        };
        match decision {
            TimerDecision::Idle => {}
            TimerDecision::Wait(after_ns) => {
                if let Some(timer) = &timer {
                    arm(timer, after_ns);
                }
            }
            TimerDecision::Resize(size) => {
                self.resize_pool(id, &pool, size, buffers, source, &events)
            }
        }
    }

    /// The source has a new size: new buffers at that size, and tell the stream. The tracker
    /// moves only once the pool has them, so a failed `Recreate` is decided again by the next
    /// frame. On the executor thread, where the pool was created.
    fn resize_pool(
        &self,
        id: CaptureId,
        pool: &Direct3D11CaptureFramePool,
        size: (i32, i32),
        buffers: i32,
        source: Source,
        events: &Arc<dyn CaptureEvents>,
    ) {
        let recreated = self.gpu.winrt_device().and_then(|device| {
            pool.Recreate(
                &device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                buffers,
                size_int(size),
            )
        });
        if let Err(e) = recreated {
            self.note_once(format!(
                "frame pool Recreate at {}x{} failed: {e}",
                size.0, size.1
            ));
            return;
        }
        if let Some(cap) = self.lock().captures.get_mut(&id) {
            cap.sizes.resized(size);
        }
        {
            let mut log = self.size_log();
            log.counts.pool_resizes += 1;
            log.resized_at = Some(now_ns());
        }
        if let Some(layout) = self.layout_for(source, size_int(size)) {
            events.layout_changed(id, layout);
        }
    }

    /// The source is gone (the item's `Closed`, or a window found closed at start): reported
    /// once per capture.
    fn on_item_closed(&self, id: CaptureId) {
        self.report_gone(id, SourceGone::Closed);
    }

    /// Reports the capture's source gone for `reason`, once per capture.
    fn report_gone(&self, id: CaptureId, reason: SourceGone) {
        let events = {
            let mut state = self.lock();
            match state.captures.get_mut(&id) {
                Some(cap) if !cap.gone_reported => {
                    cap.gone_reported = true;
                    Some(cap.events.clone())
                }
                _ => None,
            }
        };
        if let Some(events) = events {
            events.source_gone(id, reason);
        }
    }

    /// Stops and forgets the capture: a stopped capture is not started again (the stream opens
    /// a new one).
    fn stop_capture(&self, id: CaptureId) -> Result<(), MediaError> {
        let cap = self
            .lock()
            .captures
            .remove(&id)
            .ok_or(MediaError::InvalidSettings)?;
        if let (Some(r), Some(item)) = (cap.running, &cap.item) {
            stop_running(r, item);
        }
        if let Some(t) = cap.thread {
            t.control.stop();
        }
        if let Some(retry) = cap.retry {
            retry.cancel();
        }
        Ok(())
    }
}

/// Unregisters a running capture's handlers and closes its session and pool (its timer hold
/// ends with it).
fn stop_running(r: Running, item: &GraphicsCaptureItem) {
    for (timer, tick) in r.settle.iter().chain(r.watch.iter()) {
        let _ = timer.Stop();
        let _ = timer.RemoveTick(*tick);
    }
    let _ = r.pool.RemoveFrameArrived(r.frame_token);
    if let Some(t) = r.closed_token {
        let _ = item.RemoveClosed(t);
    }
    let _ = r.session.Close();
    let _ = r.pool.Close();
}

impl CaptureBackend for WgcCapture {
    fn caps(&self) -> CaptureCaps {
        CaptureCaps {
            // A region captures its whole display; the converter crops `ConvertJob::source`,
            // which follows live moves. A window is captured whole.
            target_kinds: vec![
                CaptureTargetKind::Display,
                CaptureTargetKind::Window,
                CaptureTargetKind::Region,
            ],
            // The backend never moves, resizes or raises the window it captures.
            window_fit: false,
            live_region_move: true,
            cursor_modes: vec![CursorMode::Hidden, CursorMode::Composited],
            surface_kinds: vec![SurfaceKind::D3d11Texture {
                adapter_luid: self.gpu.luid,
            }],
            pool_depth: 8,
            virtual_displays: false,
            region_in_surface: false,
        }
    }

    /// The displays. No windows are listed, although a window can be captured: which windows
    /// to offer (the ones a switcher shows, with their apps) is a rule about the desktop, and
    /// a host takes that list from where it reads the desktop (`streamcore-input-windows`'
    /// `desktop::running_apps`, whose `WindowId::native_id` is the `window_id` to open).
    fn enumerate(&self) -> Result<SourceCatalog, MediaError> {
        Ok(SourceCatalog {
            displays: self
                .outputs
                .iter()
                .enumerate()
                .map(|(i, o)| layout_of(i as u32, o, None))
                .collect(),
            windows: Vec::new(),
        })
    }

    fn observe_layout(&self, display: u32) -> Option<DisplayLayout> {
        self.outputs
            .get(display as usize)
            .map(|o| layout_of(display, o, None))
    }

    fn open(
        &self,
        spec: CaptureSpec,
        _queue: Arc<dyn SerialQueue>,
        events: Arc<dyn CaptureEvents>,
    ) -> Result<CaptureId, MediaError> {
        // Frames are delivered on the thread that starts the capture, which must be the queue's
        // own thread with a DispatcherQueue (`ExecutorThread`); `open` runs there too.
        if DispatcherQueue::GetForCurrentThread().is_err() {
            return Err(MediaError::Unsupported);
        }
        if spec.adapter_luid.is_some_and(|l| l != self.gpu.luid) {
            return Err(MediaError::Unsupported);
        }
        let choice = self.choice();
        let (source, item, wgc_skip, size) = match spec.target {
            CaptureTarget::Display { display_id } | CaptureTarget::Region { display_id, .. } => {
                let output = self
                    .outputs
                    .get(display_id as usize)
                    .ok_or(MediaError::SourceGone)?;
                // WGC where it may be used and works; otherwise the capture opens for the next
                // method, which `start` starts.
                let made = if !order(choice).contains(&CaptureMethod::Wgc) {
                    Err(CaptureSkip::Forced)
                } else if !wgc_supported() {
                    Err(CaptureSkip::NotSupported)
                } else {
                    capture_item_for_monitor(output.hmonitor).map_err(|e| skip_for(hresult(&e)))
                };
                // A display whose monitor is gone (a stale handle) is a source that is gone,
                // not a reason for another method.
                if made.is_err() && monitor_rect_now(output.hmonitor).is_none() {
                    return Err(MediaError::SourceGone);
                }
                let (item, skip) = match made {
                    Ok(item) => (Some(item), None),
                    Err(skip) => match after_failure(CaptureMethod::Wgc, skip, choice) {
                        AfterFailure::Next(skip) => (None, Some(skip)),
                        AfterFailure::DeviceLost => return Err(MediaError::DeviceLost),
                        AfterFailure::Stop(CaptureSkip::NotSupported) => {
                            return Err(MediaError::Unsupported);
                        }
                        AfterFailure::Stop(_) => return Err(MediaError::SourceGone),
                    },
                };
                let size = match &item {
                    Some(item) => item.Size().map_err(|_| MediaError::SourceGone)?,
                    None => size_int((
                        output.desktop[2] - output.desktop[0],
                        output.desktop[3] - output.desktop[1],
                    )),
                };
                (Source::Display(display_id), item, skip, size)
            }
            CaptureTarget::Window { window_id } => {
                // A window has WGC only.
                if !window_allowed(choice) || !wgc_supported() {
                    return Err(MediaError::Unsupported);
                }
                // An id that is no handle here is a wrong setting, and so is a window that is
                // there but that WGC will not capture; a window that has closed is a source
                // that is gone.
                let handle = handle_from_native_id(window_id).ok_or(MediaError::InvalidSettings)?;
                if !hwnd::exists(handle) {
                    return Err(MediaError::SourceGone);
                }
                let item = hwnd::capture_item(handle).map_err(|_| {
                    if hwnd::exists(handle) {
                        MediaError::InvalidSettings
                    } else {
                        MediaError::SourceGone
                    }
                })?;
                let size = item.Size().map_err(|_| MediaError::SourceGone)?;
                (Source::Window(handle), Some(item), None, size)
            }
            _ => return Err(MediaError::Unsupported),
        };
        // A window's sizes settle before the pool follows; a display's mode change is one
        // step and is adopted at once. An item with no size yet gets a placeholder pool.
        let sizes = SizeTracker::new(
            (size.Width, size.Height),
            match source {
                Source::Window(_) => WINDOW_RESIZE_SETTLE_NS,
                Source::Display(_) => 0,
            },
        );
        let mut state = self.lock();
        state.next += 1;
        let id = state.next;
        state.captures.insert(
            id,
            Capture {
                spec,
                source,
                events,
                item,
                wgc_skip,
                sizes,
                gone_reported: false,
                first_frame: false,
                running: None,
                thread: None,
                retry: None,
                in_effect: Arc::new(Mutex::new(CaptureInEffect::new(CaptureMethod::Wgc))),
            },
        );
        Ok(id)
    }

    fn start(&self, id: CaptureId, op: OpToken) {
        // A capture thread answers once its method opened.
        let Some(result) = self.start_capture(id, op) else {
            return;
        };
        let started = result.is_ok();
        let capture = self
            .lock()
            .captures
            .get(&id)
            .map(|c| (c.events.clone(), c.source));
        let Some((events, source)) = capture else {
            return;
        };
        events.op_done(op, result.err());
        // `Closed` is subscribed now. A window that closed before that raised it to no one,
        // so ask once more: it is reported as any closed source is, after the start's result.
        if started && Self::window_gone(source) {
            self.on_item_closed(id);
        }
    }

    fn update(&self, id: CaptureId, update: CaptureUpdate, op: OpToken) {
        let (events, session, control, refused, source) = {
            let mut state = self.lock();
            let Some(cap) = state.captures.get_mut(&id) else {
                return;
            };
            // A region move needs nothing here: the capture holds the whole display and the
            // executor crops the new rect from the next convert on. A window has no region.
            let refused =
                update.region.is_some() && !matches!(cap.spec.target, CaptureTarget::Region { .. });
            // Kept for a WGC session started later (the later try at WGC).
            if !refused {
                if let Some(ns) = update.min_interval_ns {
                    cap.spec.min_interval_ns = ns;
                }
                if let Some(cursor) = update.cursor {
                    cap.spec.cursor = cursor;
                }
            }
            (
                cap.events.clone(),
                cap.running.as_ref().map(|r| r.session.clone()),
                cap.thread.as_ref().map(|t| t.control.clone()),
                refused,
                cap.source,
            )
        };
        let mut error = None;
        if refused {
            error = Some(MediaError::Unsupported);
        } else {
            // While a later try at WGC runs, both the thread and the session follow.
            if let Some(control) = control {
                if let Some(ns) = update.min_interval_ns {
                    control.set_min_interval(ns);
                }
                if let Some(cursor) = update.cursor {
                    control.set_cursor(cursor == CursorMode::Composited);
                }
            }
            if let Some(session) = session {
                if let Some(ns) = update.min_interval_ns
                    && session
                        .SetMinUpdateInterval(TimeSpan {
                            Duration: self.session_min_interval(source, ns),
                        })
                        .is_err()
                {
                    error = Some(MediaError::Unsupported);
                }
                if let Some(cursor) = update.cursor
                    && session
                        .SetIsCursorCaptureEnabled(cursor == CursorMode::Composited)
                        .is_err()
                {
                    error = Some(MediaError::Unsupported);
                }
            }
        }
        events.op_done(op, error);
    }

    fn stop(&self, id: CaptureId, op: OpToken) {
        let events = self.lock().captures.get(&id).map(|c| c.events.clone());
        let result = self.stop_capture(id);
        if let Some(events) = events {
            events.op_done(op, result.err());
        }
    }

    fn release(&self, surface: SurfaceId) {
        // A leaf: the table locks only. The WGC frame closes after they are released, or, while
        // a recorded convert still reads it, when the converter's fence passes (`Surfaces::retire`).
        let Some(entry) = self.surfaces.remove(surface) else {
            return;
        };
        if let Some(r) = &self.recorder {
            r.capture_released(surface);
        }
        drop(self.surfaces.retire(entry));
    }
}
