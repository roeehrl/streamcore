//! The rules of display capture's fallbacks (design doc 4.2), kept apart from the Windows calls so
//! they are tested anywhere: the order the capture methods are tried in, which failures move a
//! display to the next one, what a Desktop Duplication error means while it runs, how GDI is
//! paced, and what a host is told about the method in effect.
//!
//! Windows.Graphics.Capture (WGC) comes first: it captures a display or a window on any adapter,
//! and the compositor draws the pointer into it. Where WGC is not supported, fails, or delivers
//! no frame, a display is captured with DXGI Desktop Duplication instead, which reads the
//! output's desktop image on the adapter that drives it; the pointer comes separately and is
//! drawn into the copy ([`crate::pointer`]). Where that is not available either (a display-only
//! driver, a display on another adapter, a rotated display), GDI copies the screen into memory
//! with `BitBlt`, which works on any driver, and the copy is uploaded to the stream's device.
//! A method passed over for a reason that passes is tried again later ([`retries_later`]) and
//! takes the display back once it works. A window has WGC only.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How a display (or window) is captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureMethod {
    /// Windows.Graphics.Capture: a display or a window, on any adapter.
    Wgc,
    /// DXGI Desktop Duplication: a display, on the adapter that drives it, on a thread of its own.
    DesktopDuplication,
    /// GDI `BitBlt` from the screen into memory, polled at the stream's frame interval (about 30
    /// times a second while it has none) and uploaded: a display, on any driver, on a thread of
    /// its own. Every frame costs the CPU.
    Gdi,
}

impl CaptureMethod {
    /// The method's name, for a note or a host's UI.
    pub fn name(self) -> &'static str {
        match self {
            CaptureMethod::Wgc => "Windows.Graphics.Capture",
            CaptureMethod::DesktopDuplication => "Desktop Duplication",
            CaptureMethod::Gdi => "GDI",
        }
    }

    /// Whether every frame is copied by the CPU (GDI): the basic capture a host may want to
    /// mention, slower and heavier than the others.
    pub fn on_cpu(self) -> bool {
        self == CaptureMethod::Gdi
    }
}

/// Which capture methods a display may use. A stream uses [`CaptureChoice::Auto`]; the others
/// are the bench's `--capture`, to measure one method on a computer where an earlier one works.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureChoice {
    /// WGC first, then the fallbacks.
    #[default]
    Auto,
    /// WGC only: a display it cannot capture gets no capture.
    Wgc,
    /// Desktop Duplication only, also where WGC works.
    DesktopDuplication,
    /// GDI only, also where the others work.
    Gdi,
}

/// The methods a display is tried with, in order, the first that starts being used.
pub fn order(choice: CaptureChoice) -> Vec<CaptureMethod> {
    match choice {
        CaptureChoice::Auto => vec![
            CaptureMethod::Wgc,
            CaptureMethod::DesktopDuplication,
            CaptureMethod::Gdi,
        ],
        CaptureChoice::Wgc => vec![CaptureMethod::Wgc],
        CaptureChoice::DesktopDuplication => vec![CaptureMethod::DesktopDuplication],
        CaptureChoice::Gdi => vec![CaptureMethod::Gdi],
    }
}

/// Whether a window can be captured with `choice`: windows have WGC only.
pub fn window_allowed(choice: CaptureChoice) -> bool {
    order(choice).contains(&CaptureMethod::Wgc)
}

/// Why a method was passed over for the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureSkip {
    /// Left out on purpose ([`CaptureChoice`]).
    Forced,
    /// WGC: `GraphicsCaptureSession::IsSupported` is false on this Windows.
    NotSupported,
    /// The method answered that it cannot capture this display (the `HRESULT`): not
    /// implemented, not registered, not supported by the driver.
    NotAvailable(u32),
    /// The method failed otherwise (the `HRESULT`).
    Failed(u32),
    /// WGC started but delivered no frame within [`WGC_FIRST_FRAME_NS`].
    NoFrames,
    /// Desktop Duplication: the display is driven by another adapter than the stream's device.
    OtherAdapter,
    /// Desktop Duplication: the display is rotated, and duplication gives its image as the panel
    /// scans it out, not upright.
    Rotated,
}

impl CaptureSkip {
    /// The reason in words, for a note.
    pub fn reason(self) -> String {
        match self {
            CaptureSkip::Forced => "left out on request".into(),
            CaptureSkip::NotSupported => "not supported on this Windows".into(),
            CaptureSkip::NotAvailable(code) => format!("not available ({code:#010x})"),
            CaptureSkip::Failed(code) => format!("failed ({code:#010x})"),
            CaptureSkip::NoFrames => format!(
                "delivered no frame in {} s",
                WGC_FIRST_FRAME_NS / 1_000_000_000
            ),
            CaptureSkip::OtherAdapter => "the display is on another adapter".into(),
            CaptureSkip::Rotated => "the display is rotated".into(),
        }
    }
}

/// A method passed over, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassedOver {
    pub method: CaptureMethod,
    pub skip: CaptureSkip,
}

/// The capture method a capture is using, and the ones it passed over to get there. A host
/// reads it to say which capture is in effect (`WgcCapture::last_in_effect`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureInEffect {
    pub method: CaptureMethod,
    pub passed_over: Vec<PassedOver>,
}

impl CaptureInEffect {
    pub fn new(method: CaptureMethod) -> Self {
        Self {
            method,
            passed_over: Vec::new(),
        }
    }

    /// Whether the capture fell back from WGC.
    pub fn fell_back(&self) -> bool {
        self.method != CaptureMethod::Wgc
    }

    /// One line for a note: the method, then what was passed over and why.
    pub fn describe(&self) -> String {
        match self.passed_over.is_empty() {
            true => self.method.name().to_string(),
            false => format!("{}; {}", self.method.name(), self.reasons()),
        }
    }

    /// What was passed over and why, for a note.
    pub fn reasons(&self) -> String {
        self.passed_over
            .iter()
            .map(|p| format!("{}: {}", p.method.name(), p.skip.reason()))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// What a failed capture call means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFailure {
    /// This method cannot capture here: trying it again changes nothing.
    NotAvailable,
    /// The GPU device was removed, reset or hung: no capture helps until it is rebuilt.
    DeviceLost,
    /// Anything else: it may work a moment later (the secure desktop is up, a mode change is in
    /// progress, another process holds the output).
    Transient,
}

/// `HRESULT`s that mean "this method cannot capture here": `E_NOTIMPL`, `E_NOINTERFACE`,
/// `CLASS_E_CLASSNOTAVAILABLE`, `REGDB_E_CLASSNOTREG`, `ERROR_NOT_SUPPORTED`, `E_INVALIDARG`
/// (Desktop Duplication on a device of another adapter), `DXGI_ERROR_NOT_FOUND` and
/// `DXGI_ERROR_UNSUPPORTED` (a display-only driver, a hybrid laptop's other GPU).
const NOT_AVAILABLE: [u32; 8] = [
    0x8000_4001,
    0x8000_4002,
    0x8004_0111,
    0x8004_0154,
    0x8007_0032,
    0x8007_0057,
    0x887A_0002,
    0x887A_0004,
];

/// `DXGI_ERROR_WAIT_TIMEOUT`: `AcquireNextFrame` saw no new frame in its time.
pub const DXGI_ERROR_WAIT_TIMEOUT: u32 = 0x887A_0027;

/// The kind of failure an `HRESULT` from a capture call is. A code that is not known to mean
/// "cannot" counts as transient.
pub fn classify_capture_error(hresult: u32) -> CaptureFailure {
    if crate::software::is_device_lost_code(hresult) {
        CaptureFailure::DeviceLost
    } else if NOT_AVAILABLE.contains(&hresult) {
        CaptureFailure::NotAvailable
    } else {
        CaptureFailure::Transient
    }
}

/// What a method's failure to start leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFailure {
    /// The next method in the order, passing this one over for this reason.
    Next(CaptureSkip),
    /// The device is gone: report that, and start nothing.
    DeviceLost,
    /// No method is left (the choice allows only this one): the capture fails.
    Stop(CaptureSkip),
}

/// Decides what follows `method` failing to start for `skip`, under `choice`. A lost device is
/// never answered with another method, since every one needs the device; anything else, a
/// transient failure too, moves to the next method if there is one, so a host is not left
/// without a picture.
pub fn after_failure(
    method: CaptureMethod,
    skip: CaptureSkip,
    choice: CaptureChoice,
) -> AfterFailure {
    let lost = match skip {
        CaptureSkip::NotAvailable(code) | CaptureSkip::Failed(code) => {
            classify_capture_error(code) == CaptureFailure::DeviceLost
        }
        _ => false,
    };
    if lost {
        return AfterFailure::DeviceLost;
    }
    let methods = order(choice);
    // A method the choice left out is followed by the first one it allows.
    let next = match methods.iter().position(|m| *m == method) {
        Some(i) => methods.get(i + 1),
        None => methods.first(),
    };
    match next {
        Some(_) => AfterFailure::Next(skip),
        None => AfterFailure::Stop(skip),
    }
}

/// The skip an `HRESULT` from a failed start stands for.
pub fn skip_for(hresult: u32) -> CaptureSkip {
    match classify_capture_error(hresult) {
        CaptureFailure::NotAvailable => CaptureSkip::NotAvailable(hresult),
        _ => CaptureSkip::Failed(hresult),
    }
}

/// How long a display capture started with WGC waits for its first frame before it moves to the
/// next method. WGC delivers a display's current picture as soon as it starts, so nothing in
/// this time means it will deliver nothing (a virtual display adapter, some remote sessions), or
/// nothing yet (a display asleep, a GPU too busy to compose): WGC is tried again later.
pub const WGC_FIRST_FRAME_NS: u64 = 2_000_000_000;

/// The first-frame watch of a WGC display capture, `since_start_ns` after its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstFrame {
    /// A frame arrived: nothing to watch.
    Arrived,
    /// None yet: look again in this many ns.
    Wait(u64),
    /// None in [`WGC_FIRST_FRAME_NS`]: move to the next method.
    NoFrames,
}

pub fn first_frame(arrived: bool, since_start_ns: u64) -> FirstFrame {
    if arrived {
        FirstFrame::Arrived
    } else if since_start_ns >= WGC_FIRST_FRAME_NS {
        FirstFrame::NoFrames
    } else {
        FirstFrame::Wait(WGC_FIRST_FRAME_NS - since_start_ns)
    }
}

/// A test failure injected into WGC (the bench's `--fail-wgc`), to exercise the fallbacks on a
/// computer where WGC works. It applies to every session started, or to the first `starts`
/// only, so the later try at WGC ([`retries_later`]) can be seen to bring it back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InjectedWgcFailure {
    pub kind: InjectedWgcKind,
    /// How many sessions fail (`None`: every one).
    pub starts: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectedWgcKind {
    /// The capture session fails to start with this `HRESULT`.
    Start(u32),
    /// The session starts and every frame it delivers is dropped unseen.
    NoFrames,
}

/// The longest `AcquireNextFrame` waits at a time, so a stop is seen within it.
pub const ACQUIRE_SLICE_MS: u32 = 100;

/// What one Desktop Duplication error leads to while the capture runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicationStep {
    /// No new frame in the wait: wait again.
    NoNewFrame,
    /// The duplication is no longer valid (`DXGI_ERROR_ACCESS_LOST` after a desktop switch, a
    /// mode change or the secure desktop, or any other error): make a new one.
    Recreate,
    /// Making a new one failed for a reason that passes: keep the last picture and try again
    /// after this long.
    Retry(Duration),
    /// The method cannot capture this display any more: the next method, for this reason.
    Next(CaptureSkip),
    /// The device is gone: deliver nothing until the stream rebuilds it, looking again after
    /// [`DEVICE_LOST_WAIT`].
    DeviceLost,
}

/// How long a capture whose device was lost waits before it looks again.
pub const DEVICE_LOST_WAIT: Duration = Duration::from_secs(1);

/// The step after `AcquireNextFrame` failed with `hresult` (or a frame came that cannot be
/// used: `DXGI_ERROR_UNSUPPORTED` for a desktop image in another format than BGRA).
pub fn after_acquire(hresult: u32) -> DuplicationStep {
    if hresult == DXGI_ERROR_WAIT_TIMEOUT {
        return DuplicationStep::NoNewFrame;
    }
    match classify_capture_error(hresult) {
        CaptureFailure::DeviceLost => DuplicationStep::DeviceLost,
        CaptureFailure::NotAvailable => DuplicationStep::Next(CaptureSkip::NotAvailable(hresult)),
        CaptureFailure::Transient => DuplicationStep::Recreate,
    }
}

/// The step after making a new duplication failed with `hresult`, the `failures`-th time in a
/// row (1 for the first). While the secure desktop or a lock screen is up, or a mode change is
/// in progress, it fails with access denied or a code that passes, for as long as that lasts:
/// the capture keeps its last picture and tries again, sooner at first, then once a second. An
/// answer that it cannot capture moves to the next method.
pub fn after_recreate(hresult: u32, failures: u32) -> DuplicationStep {
    match classify_capture_error(hresult) {
        CaptureFailure::DeviceLost => DuplicationStep::DeviceLost,
        CaptureFailure::NotAvailable => DuplicationStep::Next(CaptureSkip::NotAvailable(hresult)),
        CaptureFailure::Transient => DuplicationStep::Retry(recreate_delay(failures)),
    }
}

/// The first wait before another try at a new duplication; each failure in a row doubles it, up
/// to [`MAX_RECREATE_DELAY`].
pub const FIRST_RECREATE_DELAY: Duration = Duration::from_millis(50);
pub const MAX_RECREATE_DELAY: Duration = Duration::from_secs(1);

pub fn recreate_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    FIRST_RECREATE_DELAY
        .saturating_mul(1 << doublings)
        .min(MAX_RECREATE_DELAY)
}

/// Whether a display that moved off `method` for `skip` tries it again later, while a method
/// after it keeps the picture coming: WGC when it delivered no first frame (a display asleep
/// when the stream started, a GPU too busy to compose in time) or failed to start for a reason
/// that passes; Desktop Duplication when it failed at its start for a reason that passes (access
/// denied while the secure desktop is up, too many duplications of the output), with GDI as the
/// stopgap. Not a method that is not supported or not available, which a later try does not
/// change.
pub fn retries_later(method: CaptureMethod, skip: CaptureSkip) -> bool {
    let passes = matches!(skip, CaptureSkip::Failed(code)
        if classify_capture_error(code) == CaptureFailure::Transient);
    match method {
        CaptureMethod::Wgc => passes || skip == CaptureSkip::NoFrames,
        CaptureMethod::DesktopDuplication => passes,
        CaptureMethod::Gdi => false,
    }
}

/// The first wait before a method passed over is tried again ([`retries_later`]); each try that
/// fails doubles it, up to [`MAX_RETRY_LATER`]. The method in effect keeps the picture coming
/// meanwhile.
pub const FIRST_RETRY_LATER: Duration = Duration::from_secs(15);
pub const MAX_RETRY_LATER: Duration = Duration::from_secs(240);

/// The wait before the next try, after `tries` tries that failed (0 before the first).
pub fn retry_later_delay(tries: u32) -> Duration {
    FIRST_RETRY_LATER
        .saturating_mul(1 << tries.min(16))
        .min(MAX_RETRY_LATER)
}

/// Whether a running method that cannot go on for `skip`, with no method after it, keeps the
/// last picture and tries again instead of ending the capture: a display turned to a rotated
/// orientation, which Desktop Duplication does not deliver upright, may turn back.
pub fn waits_out(skip: CaptureSkip) -> bool {
    skip == CaptureSkip::Rotated
}

/// How long a capture thread waits before it takes the next frame, `since_last_ns` after it
/// delivered one (Desktop Duplication) or last looked (GDI), for an interval of `interval_ns`
/// (0: none). Frames that came meanwhile are not lost: Desktop Duplication accumulates them
/// into its next one, and GDI copies the screen as it is when it looks.
pub fn wait_before_next(since_last_ns: Option<u64>, interval_ns: u64) -> u64 {
    since_last_ns.map_or(0, |since| interval_ns.saturating_sub(since))
}

/// The interval GDI looks at the screen at while the stream sets none: about 30 times a second
/// (or the display's refresh interval, if that is longer). Each look is a copy of the whole
/// screen, a pass over every pixel, a compare and an upload, all on the CPU, so the refresh rate
/// (60 Hz and up) would cost more than a basic capture is worth.
pub const GDI_IDLE_POLL_NS: u64 = 33_333_333;

/// The interval GDI looks at the screen at: the stream's frame interval (its minimum interval),
/// else [`GDI_IDLE_POLL_NS`]. GDI has no event for a change, so it polls, and delivers a frame
/// only when the copy differs from the last one.
pub fn gdi_poll_interval_ns(min_interval_ns: u64, refresh_ns: Option<u64>) -> u64 {
    match (min_interval_ns, refresh_ns) {
        (0, Some(refresh)) => refresh.max(GDI_IDLE_POLL_NS),
        (0, None) => GDI_IDLE_POLL_NS,
        (min, _) => min,
    }
}

/// Makes every pixel of a BGRA `frame` opaque (`BitBlt` leaves the alpha byte undefined, and a
/// video processor may blend by it), then says whether it differs from `last`, the previous
/// frame, which it replaces when it does. An empty `last` always differs.
pub fn opaque_and_changed(frame: &mut [u8], last: &mut Vec<u8>) -> bool {
    for px in frame.as_chunks_mut::<4>().0 {
        px[3] = 0xFF;
    }
    if last.as_slice() == &*frame {
        return false;
    }
    last.clear();
    last.extend_from_slice(frame);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const E_FAIL: u32 = 0x8000_4005;
    const E_ACCESSDENIED: u32 = 0x8007_0005;
    const E_NOTIMPL: u32 = 0x8000_4001;
    const DXGI_ERROR_UNSUPPORTED: u32 = 0x887A_0004;
    const DXGI_ERROR_ACCESS_LOST: u32 = 0x887A_0026;
    const DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: u32 = 0x887A_0022;
    const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;
    const DXGI_ERROR_INVALID_CALL: u32 = 0x887A_0001;

    #[test]
    fn the_order_starts_with_wgc_and_a_choice_leaves_the_others_out() {
        use CaptureMethod::{DesktopDuplication, Gdi, Wgc};
        assert_eq!(
            order(CaptureChoice::Auto),
            vec![Wgc, DesktopDuplication, Gdi]
        );
        assert_eq!(order(CaptureChoice::Wgc), vec![Wgc]);
        assert_eq!(
            order(CaptureChoice::DesktopDuplication),
            vec![DesktopDuplication]
        );
        assert_eq!(order(CaptureChoice::Gdi), vec![Gdi]);
        assert!(window_allowed(CaptureChoice::Auto));
        assert!(window_allowed(CaptureChoice::Wgc));
        assert!(!window_allowed(CaptureChoice::DesktopDuplication));
        assert!(!window_allowed(CaptureChoice::Gdi));
        assert!(Gdi.on_cpu() && !Wgc.on_cpu() && !DesktopDuplication.on_cpu());
    }

    #[test]
    fn capture_errors_are_told_apart() {
        use CaptureFailure::{DeviceLost, NotAvailable, Transient};
        for code in [E_NOTIMPL, 0x8000_4002, 0x8004_0154, DXGI_ERROR_UNSUPPORTED] {
            assert_eq!(classify_capture_error(code), NotAvailable, "{code:#x}");
        }
        for code in [DXGI_ERROR_DEVICE_REMOVED, 0x887A_0006, 0x887A_0007] {
            assert_eq!(classify_capture_error(code), DeviceLost, "{code:#x}");
        }
        for code in [
            E_FAIL,
            E_ACCESSDENIED,
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
            0xDEAD_BEEF,
        ] {
            assert_eq!(classify_capture_error(code), Transient, "{code:#x}");
        }
        assert_eq!(skip_for(E_NOTIMPL), CaptureSkip::NotAvailable(E_NOTIMPL));
        assert_eq!(skip_for(E_FAIL), CaptureSkip::Failed(E_FAIL));
    }

    #[test]
    fn a_wgc_failure_moves_a_display_on_unless_the_device_is_lost() {
        use CaptureMethod::{DesktopDuplication, Gdi, Wgc};
        // Any failure, a transient one too, and no frames at all: the next method.
        for skip in [
            CaptureSkip::NotSupported,
            CaptureSkip::NotAvailable(E_NOTIMPL),
            CaptureSkip::Failed(E_FAIL),
            CaptureSkip::NoFrames,
        ] {
            assert_eq!(
                after_failure(Wgc, skip, CaptureChoice::Auto),
                AfterFailure::Next(skip)
            );
            // With WGC forced there is nothing after it.
            assert_eq!(
                after_failure(Wgc, skip, CaptureChoice::Wgc),
                AfterFailure::Stop(skip)
            );
        }
        // A lost device is never answered with another method.
        assert_eq!(
            after_failure(
                Wgc,
                CaptureSkip::Failed(DXGI_ERROR_DEVICE_REMOVED),
                CaptureChoice::Auto
            ),
            AfterFailure::DeviceLost
        );
        // A method the choice left out goes on to the first it allows.
        assert_eq!(
            after_failure(Wgc, CaptureSkip::Forced, CaptureChoice::DesktopDuplication),
            AfterFailure::Next(CaptureSkip::Forced)
        );
        // Desktop Duplication moves on to GDI, which is the last method.
        for skip in [
            CaptureSkip::OtherAdapter,
            CaptureSkip::Rotated,
            CaptureSkip::NotAvailable(DXGI_ERROR_UNSUPPORTED),
            CaptureSkip::Failed(E_ACCESSDENIED),
        ] {
            assert_eq!(
                after_failure(DesktopDuplication, skip, CaptureChoice::Auto),
                AfterFailure::Next(skip)
            );
            assert_eq!(
                after_failure(DesktopDuplication, skip, CaptureChoice::DesktopDuplication),
                AfterFailure::Stop(skip)
            );
        }
        assert_eq!(
            after_failure(Gdi, CaptureSkip::Failed(E_FAIL), CaptureChoice::Auto),
            AfterFailure::Stop(CaptureSkip::Failed(E_FAIL))
        );
    }

    #[test]
    fn gdi_polls_at_the_streams_interval() {
        assert_eq!(
            gdi_poll_interval_ns(33_333_333, Some(16_666_667)),
            33_333_333
        );
        assert_eq!(gdi_poll_interval_ns(8_333_333, None), 8_333_333);
        // No stream interval: about 30 a second, not the refresh rate.
        assert_eq!(gdi_poll_interval_ns(0, Some(6_944_444)), GDI_IDLE_POLL_NS);
        assert_eq!(gdi_poll_interval_ns(0, Some(16_666_667)), GDI_IDLE_POLL_NS);
        assert_eq!(gdi_poll_interval_ns(0, None), GDI_IDLE_POLL_NS);
        assert_eq!(gdi_poll_interval_ns(0, Some(0)), GDI_IDLE_POLL_NS);
        assert_eq!(gdi_poll_interval_ns(0, Some(50_000_000)), 50_000_000);
        // Each look is timed from the last, not from the last frame delivered.
        assert_eq!(wait_before_next(Some(10_000_000), 33_333_333), 23_333_333);
    }

    #[test]
    fn a_gdi_frame_is_made_opaque_and_delivered_only_when_it_changed() {
        let mut last = Vec::new();
        let mut frame = vec![1, 2, 3, 0, 4, 5, 6, 7];
        assert!(opaque_and_changed(&mut frame, &mut last));
        assert_eq!(frame, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        assert_eq!(last, frame);
        // The same picture, whatever its alpha bytes say: no frame.
        let mut same = vec![1, 2, 3, 9, 4, 5, 6, 0];
        assert!(!opaque_and_changed(&mut same, &mut last));
        let mut other = vec![1, 2, 4, 0, 4, 5, 6, 0];
        assert!(opaque_and_changed(&mut other, &mut last));
        assert_eq!(last, vec![1, 2, 4, 255, 4, 5, 6, 255]);
        // A cleared `last` (a frame that could not be delivered) makes the next one count.
        last.clear();
        assert!(opaque_and_changed(&mut other, &mut last));
    }

    #[test]
    fn gdi_is_a_stopgap_only_for_a_duplication_that_failed_for_a_while() {
        use CaptureMethod::{DesktopDuplication, Wgc};
        assert!(retries_later(
            DesktopDuplication,
            CaptureSkip::Failed(E_ACCESSDENIED)
        ));
        assert!(retries_later(
            DesktopDuplication,
            CaptureSkip::Failed(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE)
        ));
        for skip in [
            CaptureSkip::OtherAdapter,
            CaptureSkip::Rotated,
            CaptureSkip::NotAvailable(DXGI_ERROR_UNSUPPORTED),
            CaptureSkip::Failed(DXGI_ERROR_DEVICE_REMOVED),
            CaptureSkip::Forced,
        ] {
            assert!(!retries_later(DesktopDuplication, skip), "{skip:?}");
        }
        assert!(!retries_later(DesktopDuplication, CaptureSkip::NoFrames));
        assert!(retries_later(Wgc, CaptureSkip::NoFrames));
        assert_eq!(retry_later_delay(0), Duration::from_secs(15));
        assert_eq!(retry_later_delay(1), Duration::from_secs(30));
        assert_eq!(retry_later_delay(4), Duration::from_secs(240));
        assert_eq!(retry_later_delay(u32::MAX), MAX_RETRY_LATER);
    }

    #[test]
    fn wgc_has_two_seconds_to_deliver_its_first_frame() {
        assert_eq!(first_frame(true, 0), FirstFrame::Arrived);
        assert_eq!(
            first_frame(true, 10 * WGC_FIRST_FRAME_NS),
            FirstFrame::Arrived
        );
        assert_eq!(first_frame(false, 0), FirstFrame::Wait(WGC_FIRST_FRAME_NS));
        assert_eq!(
            first_frame(false, 500_000_000),
            FirstFrame::Wait(WGC_FIRST_FRAME_NS - 500_000_000)
        );
        assert_eq!(first_frame(false, WGC_FIRST_FRAME_NS), FirstFrame::NoFrames);
    }

    #[test]
    fn acquire_errors_wait_recreate_or_report_a_lost_device() {
        assert_eq!(
            after_acquire(DXGI_ERROR_WAIT_TIMEOUT),
            DuplicationStep::NoNewFrame
        );
        for code in [DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, E_FAIL] {
            assert_eq!(after_acquire(code), DuplicationStep::Recreate, "{code:#x}");
        }
        assert_eq!(
            after_acquire(DXGI_ERROR_DEVICE_REMOVED),
            DuplicationStep::DeviceLost
        );
        // A desktop image this capture cannot use.
        assert_eq!(
            after_acquire(DXGI_ERROR_UNSUPPORTED),
            DuplicationStep::Next(CaptureSkip::NotAvailable(DXGI_ERROR_UNSUPPORTED))
        );
    }

    #[test]
    fn a_recreate_that_fails_for_a_while_keeps_trying_with_a_growing_wait() {
        // The secure desktop: access denied for as long as it is up.
        assert_eq!(
            after_recreate(E_ACCESSDENIED, 1),
            DuplicationStep::Retry(Duration::from_millis(50))
        );
        assert_eq!(
            after_recreate(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, 2),
            DuplicationStep::Retry(Duration::from_millis(100))
        );
        assert_eq!(
            after_recreate(E_ACCESSDENIED, 100),
            DuplicationStep::Retry(MAX_RECREATE_DELAY)
        );
        assert_eq!(recreate_delay(0), FIRST_RECREATE_DELAY);
        assert_eq!(recreate_delay(u32::MAX), MAX_RECREATE_DELAY);
        // "Cannot" moves on; a lost device waits for the rebuild.
        assert_eq!(
            after_recreate(DXGI_ERROR_UNSUPPORTED, 1),
            DuplicationStep::Next(CaptureSkip::NotAvailable(DXGI_ERROR_UNSUPPORTED))
        );
        assert_eq!(
            after_recreate(DXGI_ERROR_DEVICE_REMOVED, 1),
            DuplicationStep::DeviceLost
        );
    }

    #[test]
    fn wgc_is_tried_again_later_only_for_a_failure_that_passes() {
        use CaptureMethod::{Gdi, Wgc};
        for skip in [
            CaptureSkip::NoFrames,
            CaptureSkip::Failed(E_FAIL),
            CaptureSkip::Failed(E_ACCESSDENIED),
        ] {
            assert!(retries_later(Wgc, skip), "{skip:?}");
        }
        for skip in [
            CaptureSkip::NotSupported,
            CaptureSkip::NotAvailable(E_NOTIMPL),
            CaptureSkip::Failed(DXGI_ERROR_DEVICE_REMOVED),
            CaptureSkip::Forced,
        ] {
            assert!(!retries_later(Wgc, skip), "{skip:?}");
        }
        assert!(!retries_later(Gdi, CaptureSkip::Failed(E_FAIL)));
        assert_eq!(retry_later_delay(0), Duration::from_secs(15));
        assert_eq!(retry_later_delay(1), Duration::from_secs(30));
        assert_eq!(retry_later_delay(4), Duration::from_secs(240));
        assert_eq!(retry_later_delay(u32::MAX), MAX_RETRY_LATER);
    }

    #[test]
    fn only_a_rotated_display_is_waited_out_when_no_method_is_left() {
        assert!(waits_out(CaptureSkip::Rotated));
        for skip in [
            CaptureSkip::OtherAdapter,
            CaptureSkip::NotAvailable(DXGI_ERROR_UNSUPPORTED),
            CaptureSkip::Failed(E_FAIL),
        ] {
            assert!(!waits_out(skip), "{skip:?}");
        }
    }

    #[test]
    fn a_thread_waits_out_the_minimum_interval() {
        assert_eq!(wait_before_next(None, 16_000_000), 0);
        assert_eq!(wait_before_next(Some(4_000_000), 16_000_000), 12_000_000);
        assert_eq!(wait_before_next(Some(20_000_000), 16_000_000), 0);
        assert_eq!(wait_before_next(Some(0), 0), 0);
    }

    #[test]
    fn what_is_in_effect_reads_as_one_line() {
        let mut e = CaptureInEffect::new(CaptureMethod::Wgc);
        assert!(!e.fell_back());
        assert_eq!(e.describe(), "Windows.Graphics.Capture");
        e.method = CaptureMethod::DesktopDuplication;
        e.passed_over.push(PassedOver {
            method: CaptureMethod::Wgc,
            skip: CaptureSkip::Failed(E_FAIL),
        });
        assert!(e.fell_back());
        assert_eq!(
            e.describe(),
            "Desktop Duplication; Windows.Graphics.Capture: failed (0x80004005)"
        );
        assert_eq!(CaptureSkip::NoFrames.reason(), "delivered no frame in 2 s");
    }
}
