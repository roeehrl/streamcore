//! A display captured on a thread of its own, with the methods after WGC (design doc 4.2:
//! Desktop Duplication when WGC shows nothing, GDI when neither can). `WgcCapture` starts one
//! when WGC is not supported, fails to start, or delivers no first frame; the rules are in
//! [`crate::capture_fallback`].
//!
//! [`spawn`] returns at once: the thread opens the first method that works and reports that
//! itself (the start's `op_done`, or the source gone after WGC delivered nothing), so a slow open
//! never holds the executor. It then takes frames: each is copied into a texture of its own pool
//! on the stream's device and delivered with `CaptureEvents::frame` from this thread, so convert
//! and submit run here (the device is multithread-protected, as for every stage). A texture goes
//! back to the pool once its surface is released and every convert recorded for it has completed
//! (`surfaces::Hold::Pool`). The thread waits out the stream's minimum interval between frames,
//! and stops within [`ACQUIRE_SLICE_MS`] of `Control::stop`; it is never joined on the executor.
//!
//! When WGC is tried again and delivers, `Control::hand_over` ends the thread's deliveries: it
//! waits for a frame being delivered at that moment (at most one), after which the thread
//! delivers and reports nothing more, so the stream never gets a frame of this thread after
//! WGC's.
//!
//! **Desktop Duplication** (`sys::dupl`) gives a frame when the desktop or the pointer changes.
//! The image is copied into a texture that keeps the latest desktop, then into a pool texture,
//! where the pointer is drawn when the capture shows it (`CursorMode::Composited`, as WGC's
//! `IsCursorCaptureEnabled`): the part of the frame under the pointer is read back, drawn into
//! with [`crate::pointer::draw`] and written again. A pointer that moves over an unchanged
//! desktop gives a new frame only when the pointer is shown. `DXGI_ERROR_ACCESS_LOST` (a desktop
//! switch, a mode change, the secure desktop) makes a new duplication; while that fails for a
//! reason that passes, the stream keeps its last picture. A new size is reported with
//! `CaptureEvents::layout_changed`. The first frame of a duplication is always delivered, also
//! when it reports only a pointer change, so a still desktop shows from the start and after a
//! new duplication. A display turned to a rotated orientation, with no method after this one,
//! keeps the last picture and is looked at again once a second until it is upright.
//!
//! **GDI** (`sys::gdi`) has no event for a change: the thread copies the screen once every frame
//! interval of the stream (about 30 times a second while the stream has none), with the
//! pointer drawn in by Windows when the capture shows it, makes the copy opaque, and delivers it
//! only when it differs from the last one, uploaded into a pool texture. A display that moved or
//! changed size is copied from its new rectangle; one whose monitor is gone ends the capture with
//! `source_gone` (`SourceGone::Unavailable`). A failure that passes keeps the last picture
//! and tries again. When GDI took over because Desktop Duplication failed at its start for a
//! reason that passes, the thread tries Desktop Duplication again after
//! [`crate::capture_fallback::FIRST_RETRY_LATER`], then at doubling intervals, and goes back to
//! it once it works.

use super::capture::{Notes, capture_info};
use super::surfaces::{Entry, Hold, Surfaces, TexturePool};
use super::sys::com::{Event, Mmcss, now_ns, wait_handle};
use super::sys::d3d::{Gpu, PhysicalPixels, RegionReadback, monitor_rect_now};
use super::sys::dupl::{Duplication, OpenError};
use super::sys::gdi::ScreenCopy;
use crate::capture_fallback::{
    ACQUIRE_SLICE_MS, AfterFailure, CaptureChoice, CaptureFailure, CaptureInEffect, CaptureMethod,
    CaptureSkip, DEVICE_LOST_WAIT, DuplicationStep, MAX_RECREATE_DELAY, PassedOver, after_acquire,
    after_failure, after_recreate, classify_capture_error, gdi_poll_interval_ns,
    opaque_and_changed, recreate_delay, retries_later, retry_later_delay, skip_for,
    wait_before_next, waits_out,
};
use crate::pointer::{self, PointerShape};
use crate::trace::Recorder;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use streamcore_video::{
    CaptureEvents, CaptureId, DisplayLayout, FrameStatus, MediaError, SourceGone,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// What the executor changes while the thread runs.
pub struct Control {
    stop: AtomicBool,
    wake: Event,
    min_interval_ns: AtomicU64,
    cursor: AtomicBool,
    /// Held while the thread tells the stream anything (a frame, a layout, the source gone), so
    /// `hand_over` can wait for that to end.
    gate: Mutex<()>,
    /// The size the stream last knew the display at, from this thread.
    size: Mutex<(u32, u32)>,
}

/// What the thread calls once it has opened its first method, or failed to: from the thread,
/// never on the executor.
pub type OnOpen = Box<dyn FnOnce(Result<(), MediaError>) + Send>;

impl Control {
    /// `size`: the display's size as the stream knows it.
    pub fn new(
        min_interval_ns: u64,
        cursor: bool,
        size: (u32, u32),
    ) -> Result<Arc<Self>, MediaError> {
        Ok(Arc::new(Self {
            stop: AtomicBool::new(false),
            wake: Event::new().map_err(|_| MediaError::OutOfResources)?,
            min_interval_ns: AtomicU64::new(min_interval_ns),
            cursor: AtomicBool::new(cursor),
            gate: Mutex::new(()),
            size: Mutex::new(size),
        }))
    }

    /// Asks the thread to end; it does within [`ACQUIRE_SLICE_MS`]. Never blocks.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake.set();
    }

    /// Stops the thread and waits until it can tell the stream nothing more: at most the end of
    /// one frame's delivery (its admission, convert and submit, run inline). For WGC taking the
    /// display back. Returns the size the stream last knew the display at from this thread.
    pub fn hand_over(&self) -> (u32, u32) {
        self.stop();
        drop(lock(&self.gate));
        *lock(&self.size)
    }

    /// Runs `tell` (a call into the stream) unless the thread was stopped, never at the same
    /// time as `hand_over`. False when stopped.
    fn tell(&self, tell: impl FnOnce()) -> bool {
        let _gate = lock(&self.gate);
        if self.stopped() {
            return false;
        }
        tell();
        true
    }

    pub fn set_min_interval(&self, ns: u64) {
        self.min_interval_ns.store(ns, Ordering::Relaxed);
        self.wake.set();
    }

    pub fn set_cursor(&self, shown: bool) {
        self.cursor.store(shown, Ordering::Relaxed);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Sleeps for `d`, or until `stop` or a new interval wakes it.
    fn sleep(&self, d: Duration) {
        if !d.is_zero() {
            let _ = wait_handle(self.wake.raw(), d);
        }
    }
}

/// What a capture thread needs.
pub struct Params {
    pub id: CaptureId,
    /// The display's monitor (`OutputDesc::hmonitor`).
    pub hmonitor: usize,
    pub refresh_ns: Option<u64>,
    /// The size the stream was told when the capture opened (the display's desktop rectangle).
    pub size: (u32, u32),
    pub events: Arc<dyn CaptureEvents>,
    pub gpu: Arc<Gpu>,
    pub surfaces: Arc<Surfaces>,
    pub recorder: Option<Arc<Recorder>>,
    pub choice: CaptureChoice,
    /// The methods to try, in order (those after WGC that `choice` allows).
    pub methods: Vec<CaptureMethod>,
    /// What the capture uses, shared with `WgcCapture`; `passed_over` already holds WGC's
    /// reason.
    pub in_effect: Arc<Mutex<CaptureInEffect>>,
    pub notes: Arc<Notes>,
    /// The display's layout at a new size.
    pub layout: Box<dyn Fn((u32, u32)) -> Option<DisplayLayout> + Send>,
    /// Reports the display gone through the capture (`WgcCapture::report_gone`), so it is
    /// reported once and a later try at WGC knows; never `events.source_gone` directly.
    pub gone: Box<dyn Fn(SourceGone) + Send>,
}

/// What one try at a frame gave.
enum Grab {
    /// A new picture in `texture`, taken from `pool`; `h0` the desktop's present time.
    Frame {
        texture: ID3D11Texture2D,
        pool: Arc<TexturePool>,
        h0: Option<u64>,
    },
    /// Nothing new.
    Nothing,
    /// The display has a new size; frames of that size follow.
    Resized((u32, u32)),
    /// Keep the last picture and try again after this long.
    Wait(Duration),
    /// The method cannot go on: the next one, for this reason.
    Next(CaptureSkip),
    /// The device is gone.
    DeviceLost,
    /// The display is gone (its monitor has no rectangle any more).
    Gone,
}

trait Grabber {
    /// Waits up to `timeout_ms` for a new picture; `cursor`: draw the pointer into it.
    fn grab(&mut self, timeout_ms: u32, cursor: bool) -> Grab;

    /// The size of the frames it delivers.
    fn size(&self) -> (u32, u32);

    /// It looks for a change once every interval (GDI) rather than waiting for one: the interval
    /// runs from the last look, not from the last frame.
    fn polls(&self) -> bool {
        false
    }
}

/// Starts the thread and returns at once: the thread opens a method and calls `on_open` with
/// the result (the error is the stream's when no method opens), then captures. An error here is
/// a thread that could not be started; `on_open` is then not called.
pub fn spawn(
    params: Params,
    control: Arc<Control>,
    on_open: OnOpen,
) -> Result<JoinHandle<()>, MediaError> {
    std::thread::Builder::new()
        .name("display-capture".into())
        .spawn(move || run(params, &control, on_open))
        .map_err(|_| MediaError::OutOfResources)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Opens `method`; the reason it was passed over otherwise.
fn open(p: &Params, method: CaptureMethod) -> Result<Box<dyn Grabber>, CaptureSkip> {
    match method {
        CaptureMethod::DesktopDuplication => {
            DuplicationGrabber::open(p).map(|g| Box::new(g) as Box<dyn Grabber>)
        }
        CaptureMethod::Gdi => GdiGrabber::open(p).map(|g| Box::new(g) as Box<dyn Grabber>),
        // WGC runs on the executor, never here.
        CaptureMethod::Wgc => Err(CaptureSkip::Forced),
    }
}

/// Opens the first method from `p.methods[from..]` that works, recording each one passed over.
/// Returns its index and grabber, or the error for the stream when none works.
fn open_from(p: &Params, from: usize) -> Result<(usize, Box<dyn Grabber>), MediaError> {
    for (i, method) in p.methods.iter().copied().enumerate().skip(from) {
        match open(p, method) {
            Ok(grabber) => {
                lock(&p.in_effect).method = method;
                return Ok((i, grabber));
            }
            Err(skip) => {
                lock(&p.in_effect)
                    .passed_over
                    .push(PassedOver { method, skip });
                match after_failure(method, skip, p.choice) {
                    AfterFailure::Next(_) => {}
                    AfterFailure::DeviceLost => return Err(MediaError::DeviceLost),
                    AfterFailure::Stop(_) => return Err(MediaError::Unsupported),
                }
            }
        }
    }
    Err(MediaError::Unsupported)
}

/// A stopgap GDI capture's next try at Desktop Duplication.
struct RetryLater {
    /// Tries that failed so far.
    tries: u32,
    at_ns: u64,
}

impl RetryLater {
    fn after(tries: u32) -> Self {
        Self {
            tries,
            at_ns: now_ns().saturating_add(retry_later_delay(tries).as_nanos() as u64),
        }
    }
}

/// When the method opened at `index` is GDI standing in for Desktop Duplication that failed at
/// its start for a reason that passes: the first try at Desktop Duplication again.
fn retry_plan(p: &Params, index: usize) -> Option<RetryLater> {
    let gdi = p.methods[index] == CaptureMethod::Gdi;
    let stopgap = lock(&p.in_effect)
        .passed_over
        .iter()
        .any(|o| o.method == CaptureMethod::DesktopDuplication && retries_later(o.method, o.skip));
    (gdi && stopgap).then(|| RetryLater::after(0))
}

/// Tries Desktop Duplication again once `retry` is due; on success it is the method in effect
/// and no longer passed over.
fn retry_duplication(p: &Params, retry: &mut Option<RetryLater>) -> Option<DuplicationGrabber> {
    let due = retry.as_ref().is_some_and(|r| now_ns() >= r.at_ns);
    if !due {
        return None;
    }
    let method = CaptureMethod::DesktopDuplication;
    match DuplicationGrabber::open(p) {
        Ok(g) => {
            let mut in_effect = lock(&p.in_effect);
            in_effect.method = method;
            in_effect.passed_over.retain(|o| o.method != method);
            *retry = None;
            Some(g)
        }
        Err(skip) => {
            for o in lock(&p.in_effect).passed_over.iter_mut() {
                if o.method == method {
                    o.skip = skip;
                }
            }
            let tries = retry.as_ref().map_or(0, |r| r.tries).saturating_add(1);
            *retry = retries_later(method, skip).then(|| RetryLater::after(tries));
            None
        }
    }
}

/// Tells the stream about a new size after the capture moved to another method.
fn switched(p: &Params, control: &Control, from: (u32, u32), to: (u32, u32)) {
    p.notes
        .note(format!("capture: {}", lock(&p.in_effect).describe()));
    if from != to {
        resized(p, control, to);
    }
}

fn run(p: Params, control: &Control, on_open: OnOpen) {
    // Desktop coordinates and duplication in physical pixels, whatever the host's awareness.
    let _physical = PhysicalPixels::new();
    let mmcss = Mmcss::capture();
    let opened = open_from(&p, 0);
    p.notes.note(match &opened {
        Ok(_) => format!("capture: {}", lock(&p.in_effect).describe()),
        Err(e) => format!(
            "capture: no method started ({e}): {}",
            lock(&p.in_effect).reasons()
        ),
    });
    let (mut index, mut grabber) = match opened {
        Ok(opened) => {
            on_open(Ok(()));
            opened
        }
        Err(e) => {
            on_open(Err(e));
            return;
        }
    };
    if let Err(e) = &mmcss {
        p.notes.note_once(format!("capture thread MMCSS: {e}"));
    }
    // The method's frames have another size than the stream was told (a scaled desktop).
    if grabber.size() != p.size {
        resized(&p, control, grabber.size());
    }
    let mut retry = retry_plan(&p, index);
    // When the last frame was delivered, and when GDI last looked.
    let mut last: Option<u64> = None;
    let mut looked: Option<u64> = None;
    while !control.stopped() {
        if let Some(g) = retry_duplication(&p, &mut retry) {
            let from = grabber.size();
            index = p
                .methods
                .iter()
                .position(|m| *m == CaptureMethod::DesktopDuplication)
                .unwrap_or(index);
            grabber = Box::new(g);
            switched(&p, control, from, grabber.size());
            continue;
        }
        let min = control.min_interval_ns.load(Ordering::Relaxed);
        let wait = if grabber.polls() {
            let poll = gdi_poll_interval_ns(min, p.refresh_ns);
            wait_before_next(looked.map(|t| now_ns().saturating_sub(t)), poll)
        } else {
            let min = crate::clock::capture_min_interval_ns(min, p.refresh_ns);
            wait_before_next(last.map(|t| now_ns().saturating_sub(t)), min)
        };
        if wait > 0 {
            control.sleep(Duration::from_nanos(wait));
            continue;
        }
        looked = Some(now_ns());
        match grabber.grab(ACQUIRE_SLICE_MS, control.cursor.load(Ordering::Relaxed)) {
            Grab::Frame { texture, pool, h0 } => {
                let mut frame = Some((texture, pool));
                control.tell(|| {
                    if let Some((texture, pool)) = frame.take() {
                        deliver(&p, texture, pool, h0);
                    }
                });
                if let Some((texture, pool)) = frame {
                    // Stopped: the texture was never delivered.
                    pool.give(texture);
                    break;
                }
                last = Some(now_ns());
            }
            Grab::Nothing => {}
            Grab::Resized(size) => resized(&p, control, size),
            Grab::Wait(d) => control.sleep(d),
            Grab::DeviceLost => {
                p.notes.note_once(
                    "capture thread: the device was lost; nothing is delivered until the stream \
                     rebuilds it"
                        .into(),
                );
                control.sleep(DEVICE_LOST_WAIT);
            }
            Grab::Gone => {
                p.notes.note(format!(
                    "capture: {}: the display is gone",
                    p.methods[index].name()
                ));
                control.tell(|| p.events.source_gone(p.id, SourceGone::Unavailable));
                return;
            }
            Grab::Next(skip) => {
                let method = p.methods[index];
                let next = match after_failure(method, skip, p.choice) {
                    AfterFailure::Next(_) => {
                        lock(&p.in_effect)
                            .passed_over
                            .push(PassedOver { method, skip });
                        open_from(&p, index + 1).ok()
                    }
                    AfterFailure::Stop(skip) if waits_out(skip) => {
                        p.notes.note_once(format!(
                            "capture: {} paused ({}); the last picture stays until it can go on",
                            method.name(),
                            skip.reason()
                        ));
                        control.sleep(MAX_RECREATE_DELAY);
                        continue;
                    }
                    AfterFailure::DeviceLost | AfterFailure::Stop(_) => None,
                };
                match next {
                    Some((i, g)) => {
                        let from = grabber.size();
                        (index, grabber) = (i, g);
                        retry = retry_plan(&p, index);
                        switched(&p, control, from, grabber.size());
                    }
                    None => {
                        p.notes.note(format!(
                            "capture: {} stopped ({}) and no method is left",
                            method.name(),
                            skip.reason()
                        ));
                        control.tell(|| (p.gone)(SourceGone::Unavailable));
                        return;
                    }
                }
            }
        }
    }
}

/// Tells the stream the display has a new size.
fn resized(p: &Params, control: &Control, size: (u32, u32)) {
    control.tell(|| {
        *lock(&control.size) = size;
        if let Some(layout) = (p.layout)(size) {
            p.events.layout_changed(p.id, layout);
        }
    });
}

/// Hands a frame to the stream, from this thread.
fn deliver(p: &Params, texture: ID3D11Texture2D, pool: Arc<TexturePool>, h0: Option<u64>) {
    let h1 = now_ns();
    let content = pool.size;
    let surface = p.surfaces.insert(Entry::Capture {
        texture,
        hold: Hold::Pool(pool),
        read_until: 0,
        content,
    });
    if let Some(r) = &p.recorder {
        r.captured(surface, h0, h1, 0);
    }
    let info = capture_info(surface, p.gpu.luid, content, h1, h0);
    // No lock held: this may drain the stream inline (convert and submit run now).
    p.events.frame(p.id, None, info, FrameStatus::Complete);
}

/// The pointer as the duplication last reported it.
#[derive(Default)]
struct Pointer {
    at: (i32, i32),
    visible: bool,
    shape: Option<PointerShape>,
}

struct DuplicationGrabber {
    gpu: Arc<Gpu>,
    hmonitor: usize,
    notes: Arc<Notes>,
    /// `None` after the duplication was lost, until a new one is made.
    dupl: Option<Duplication>,
    /// Tries at a new duplication that failed in a row.
    failures: u32,
    pool: Arc<TexturePool>,
    /// The latest desktop image, without the pointer.
    desktop: Option<ID3D11Texture2D>,
    pointer: Pointer,
    readback: RegionReadback,
    /// The desktop texture holds a change no frame has delivered yet (every pool texture was
    /// held): the next try delivers it, also when nothing new comes.
    pending: bool,
    /// The duplication is new: its first frame is copied and delivered whatever it reports (it
    /// may report only the pointer on a still desktop).
    fresh: bool,
}

fn skip_of(e: OpenError) -> CaptureSkip {
    match e {
        OpenError::OtherAdapter => CaptureSkip::OtherAdapter,
        OpenError::Rotated => CaptureSkip::Rotated,
        OpenError::Code(code) => skip_for(code),
    }
}

impl DuplicationGrabber {
    fn open(p: &Params) -> Result<Self, CaptureSkip> {
        let dupl = Duplication::open(&p.gpu, p.hmonitor).map_err(skip_of)?;
        Ok(Self {
            gpu: p.gpu.clone(),
            hmonitor: p.hmonitor,
            notes: p.notes.clone(),
            pool: TexturePool::new(dupl.size()),
            dupl: Some(dupl),
            failures: 0,
            desktop: None,
            pointer: Pointer::default(),
            readback: RegionReadback::new(&p.gpu),
            pending: false,
            fresh: true,
        })
    }

    /// A new duplication after the last was lost.
    fn reopen(&mut self) -> Grab {
        match Duplication::open(&self.gpu, self.hmonitor) {
            Ok(dupl) => {
                self.failures = 0;
                self.fresh = true;
                let size = dupl.size();
                self.dupl = Some(dupl);
                if size == self.pool.size {
                    return Grab::Nothing;
                }
                self.pool = TexturePool::new(size);
                self.desktop = None;
                Grab::Resized(size)
            }
            Err(OpenError::Code(code)) => {
                self.failures = self.failures.saturating_add(1);
                match after_recreate(code, self.failures) {
                    DuplicationStep::Retry(d) => Grab::Wait(d),
                    DuplicationStep::Next(skip) => Grab::Next(skip),
                    DuplicationStep::DeviceLost => Grab::DeviceLost,
                    DuplicationStep::NoNewFrame | DuplicationStep::Recreate => Grab::Nothing,
                }
            }
            Err(e) => Grab::Next(skip_of(e)),
        }
    }

    /// Draws the pointer into `out`, if it is shown and over this display.
    fn draw_pointer(&mut self, out: &ID3D11Texture2D) {
        let Pointer {
            at,
            visible: true,
            shape: Some(shape),
        } = &self.pointer
        else {
            return;
        };
        let Some(region) = pointer::area(shape, *at, self.pool.size) else {
            return;
        };
        let rect = (region.x, region.y, region.width, region.height);
        let pitch = region.width as usize * 4;
        let drawn = self
            .readback
            .read(&self.gpu, out, rect)
            .and_then(|mut pixels| {
                if pointer::draw(shape, *at, region, &mut pixels, pitch) {
                    self.gpu.upload(out, rect, &pixels, pitch)
                } else {
                    Ok(())
                }
            });
        if let Err(e) = drawn {
            self.notes.note_once(format!(
                "Desktop Duplication: the pointer was not drawn: {e}"
            ));
        }
    }

    /// A frame from the desktop texture, with the pointer drawn when `cursor`. `Nothing` (and
    /// the change kept pending) when there is no image yet or every pool texture is held.
    fn compose(&mut self, cursor: bool, h0: Option<u64>) -> Grab {
        let (Some(desktop), Some(out)) = (self.desktop.clone(), self.pool.take(&self.gpu)) else {
            self.pending = self.desktop.is_some();
            return Grab::Nothing;
        };
        if self.gpu.copy(&out, &desktop).is_err() {
            self.pool.give(out);
            return Grab::Nothing;
        }
        if cursor {
            self.draw_pointer(&out);
        }
        self.pending = false;
        Grab::Frame {
            texture: out,
            pool: self.pool.clone(),
            h0,
        }
    }
}

impl Grabber for DuplicationGrabber {
    fn size(&self) -> (u32, u32) {
        self.pool.size
    }

    fn grab(&mut self, timeout_ms: u32, cursor: bool) -> Grab {
        if self.pending
            && let frame @ Grab::Frame { .. } = self.compose(cursor, None)
        {
            return frame;
        }
        let Some(dupl) = self.dupl.as_mut() else {
            return self.reopen();
        };
        let frame = match dupl.acquire(timeout_ms) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Grab::Nothing,
            Err(code) => {
                return match after_acquire(code) {
                    DuplicationStep::NoNewFrame => Grab::Nothing,
                    DuplicationStep::Recreate => {
                        self.dupl = None;
                        Grab::Nothing
                    }
                    DuplicationStep::DeviceLost => {
                        self.dupl = None;
                        Grab::DeviceLost
                    }
                    DuplicationStep::Next(skip) => Grab::Next(skip),
                    DuplicationStep::Retry(d) => Grab::Wait(d),
                };
            }
        };
        let pointer_changed = frame.pointer.is_some() || frame.shape.is_some();
        if let Some(place) = frame.pointer {
            self.pointer.at = place.at;
            self.pointer.visible = place.visible;
        }
        if let Some(shape) = frame.shape {
            self.pointer.shape = Some(shape);
        }
        let copy = frame.new_image || self.fresh;
        if copy {
            let desktop = match self.desktop.take() {
                Some(d) => Some(d),
                None => self
                    .gpu
                    .create_bgra(self.pool.size.0, self.pool.size.1)
                    .ok(),
            };
            match desktop {
                Some(d) if self.gpu.copy(&d, &frame.texture).is_ok() => self.desktop = Some(d),
                _ => {
                    dupl.release();
                    return Grab::Wait(DEVICE_LOST_WAIT);
                }
            }
            self.fresh = false;
        }
        // The image is in the desktop texture: the duplication may have its buffer back.
        dupl.release();
        if !copy && !(cursor && pointer_changed) {
            return Grab::Nothing;
        }
        self.compose(cursor, frame.present_ns)
    }
}

/// The display copied with GDI, polled.
struct GdiGrabber {
    gpu: Arc<Gpu>,
    hmonitor: usize,
    notes: Arc<Notes>,
    screen: ScreenCopy,
    pool: Arc<TexturePool>,
    /// The last frame delivered, opaque; empty when the next copy must be delivered whatever it
    /// holds.
    last: Vec<u8>,
    /// Copies that failed in a row.
    failures: u32,
}

/// `E_FAIL`: the display has no rectangle (it is gone).
const E_FAIL: u32 = 0x8000_4005;

impl GdiGrabber {
    fn open(p: &Params) -> Result<Self, CaptureSkip> {
        let rect = monitor_rect_now(p.hmonitor).ok_or(CaptureSkip::Failed(E_FAIL))?;
        let screen = ScreenCopy::new(rect).map_err(skip_for)?;
        Ok(Self {
            gpu: p.gpu.clone(),
            hmonitor: p.hmonitor,
            notes: p.notes.clone(),
            pool: TexturePool::new(screen.size()),
            screen,
            last: Vec::new(),
            failures: 0,
        })
    }

    /// A copy that failed with `code`: the next method when GDI cannot capture, else the last
    /// picture kept and another try after a wait.
    fn failed(&mut self, code: u32) -> Grab {
        match classify_capture_error(code) {
            CaptureFailure::NotAvailable => Grab::Next(CaptureSkip::NotAvailable(code)),
            CaptureFailure::DeviceLost => Grab::DeviceLost,
            CaptureFailure::Transient => {
                self.failures = self.failures.saturating_add(1);
                if self.failures == 1 {
                    self.notes.note_once(format!(
                        "GDI: the screen could not be copied (0x{code:08X}); the last picture \
                         stays until it can"
                    ));
                }
                Grab::Wait(recreate_delay(self.failures))
            }
        }
    }

    /// Follows the display to a new rectangle; `Resized` when its size changed, `Gone` when its
    /// monitor has none (unplugged, or its handle no longer valid).
    fn follow(&mut self) -> Result<Option<Grab>, u32> {
        let Some(rect) = monitor_rect_now(self.hmonitor) else {
            return Ok(Some(Grab::Gone));
        };
        if rect == self.screen.rect() {
            return Ok(None);
        }
        self.screen = ScreenCopy::new(rect)?;
        self.last.clear();
        let size = self.screen.size();
        if size == self.pool.size {
            return Ok(None);
        }
        self.pool = TexturePool::new(size);
        Ok(Some(Grab::Resized(size)))
    }
}

impl Grabber for GdiGrabber {
    fn size(&self) -> (u32, u32) {
        self.pool.size
    }

    fn polls(&self) -> bool {
        true
    }

    fn grab(&mut self, _timeout_ms: u32, cursor: bool) -> Grab {
        match self.follow() {
            Ok(Some(resized)) => return resized,
            Ok(None) => {}
            Err(code) => return self.failed(code),
        }
        let pixels = match self.screen.copy(cursor) {
            Ok(pixels) => pixels,
            Err(code) => return self.failed(code),
        };
        self.failures = 0;
        if !opaque_and_changed(pixels, &mut self.last) {
            return Grab::Nothing;
        }
        let Some(out) = self.pool.take(&self.gpu) else {
            // Every texture is held: the next look delivers what it finds.
            self.last.clear();
            return Grab::Nothing;
        };
        let (w, h) = self.pool.size;
        if self
            .gpu
            .upload(&out, (0, 0, w, h), &self.last, w as usize * 4)
            .is_err()
        {
            self.pool.give(out);
            self.last.clear();
            return Grab::Nothing;
        }
        Grab::Frame {
            texture: out,
            pool: self.pool.clone(),
            h0: None,
        }
    }
}
