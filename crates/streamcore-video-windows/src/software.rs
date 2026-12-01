//! The rules of the software H.264 encoder, the last fallback after every hardware encoder
//! (design doc 4.2), kept apart from Media Foundation so they are tested anywhere: where it comes
//! in the order, the ceiling a host should plan within, how it is set up for interactive use, and
//! how a frame read back from the GPU is packed for it.
//!
//! The encoder is Microsoft's own H.264 encoder MFT, which runs on the CPU, is synchronous and
//! takes NV12 in system memory. Every frame costs a GPU-to-CPU readback and a CPU encode, so a
//! host that gets it (`EncoderCaps::hardware == false`) plans a smaller, slower stream.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Which encoders a session may use. A stream uses [`EncoderChoice::Auto`]; the others are the
/// bench's `--encoder`, to measure one tier on a computer that has both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EncoderChoice {
    /// Every hardware encoder first, then the software encoder.
    #[default]
    Auto,
    /// Hardware encoders only: a computer without one gets no encoder.
    Hardware,
    /// The software encoder only, also where a hardware encoder exists.
    Software,
}

impl EncoderChoice {
    pub fn tries_hardware(self) -> bool {
        self != EncoderChoice::Software
    }

    pub fn tries_software(self) -> bool {
        self != EncoderChoice::Hardware
    }
}

/// The order encoders are tried in, the first that configures being used: the hardware ones as
/// they were found, then the software ones. The software encoder is never ahead of a hardware
/// one, and with [`EncoderChoice::Auto`] it is always there to end the list.
pub fn order<T>(hardware: Vec<T>, software: Vec<T>, choice: EncoderChoice) -> Vec<T> {
    let hardware = choice.tries_hardware().then_some(hardware);
    let software = choice.tries_software().then_some(software);
    hardware
        .into_iter()
        .chain(software)
        .flatten()
        .collect::<Vec<T>>()
}

/// The ceiling advertised for the software encoder (`EncoderCaps::max_width`, `max_height` and
/// `max_fps`): 1920x1080 at 30 frames per second, the design's figure for it (4.2). It is what a
/// host plans within, not a limit the encoder enforces: a larger or faster session is created as
/// asked, with a note, and drops the frames the CPU cannot keep up with.
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1080;
pub const MAX_FPS: u32 = 30;

/// Whether a session asks for more than the advertised ceiling. The design's "≤ 1080p30" is read
/// as two bounds, each on its own, as a host applies `EncoderCaps`: a picture of at most
/// 1920x1080 pixels (in either orientation) and at most 30 frames per second. A smaller picture
/// does not buy a higher rate: 1280x720 at 60 is above the ceiling.
pub fn above_ceiling(width: u32, height: u32, fps: u32) -> bool {
    u64::from(width) * u64::from(height) > u64::from(MAX_WIDTH) * u64::from(MAX_HEIGHT)
        || fps > MAX_FPS
}

/// `AVEncCommonQualityVsSpeed` for the software encoder: 0, the fastest setting.
pub const QUALITY_VS_SPEED: u32 = 0;

/// `AVEncMPVGOPSize` for the software encoder: no periodic keyframe in practice (about ten hours
/// at 30 frames per second), so keyframes come only when the stream asks for one. A large number
/// rather than 0, which this encoder may read as "choose a default".
pub const GOP_FRAMES: u32 = 1 << 20;

/// The most worker threads the software encoder is given.
pub const MAX_WORKER_THREADS: u32 = 4;

/// `AVEncNumWorkerThreads` on a computer with `logical_cpus` logical processors: half of them, at
/// least one and at most [`MAX_WORKER_THREADS`], so the encoder cannot take the processors that
/// capture, the compositor and (where the adapter is a software one too) the convert pass run on.
pub fn worker_threads(logical_cpus: usize) -> u32 {
    u32::try_from(logical_cpus / 2)
        .unwrap_or(MAX_WORKER_THREADS)
        .clamp(1, MAX_WORKER_THREADS)
}

/// `eAVEncCommonRateControlMode_PeakConstrainedVBR` and `_UnconstrainedVBR`.
pub const RATE_CONTROL_PEAK_CONSTRAINED_VBR: u32 = 1;
pub const RATE_CONTROL_UNCONSTRAINED_VBR: u32 = 2;

/// The peak of the software encoder's default rate control, as a multiple of the mean.
pub const PEAK_RATIO: u32 = 2;

/// The rate control a software session is set up with, from what was asked for (`mode`, an
/// `eAVEncCommonRateControlMode`, and the peak bitrate if one was given): the mode and the peak.
///
/// Streams ask for unconstrained VBR, which was measured on hardware encoders (design doc
/// 6.3.1) and by its definition bounds only the mean. The software encoder gets
/// peak-constrained VBR instead, the peak at [`PEAK_RATIO`] times the mean: still a variable
/// rate, so a still screen's repeats need no padding, with a bound on a burst. Any other mode
/// (the bench's `--rate-control`) is kept as asked.
pub fn rate_control(mode: u32, bitrate: u32, max_bitrate: Option<u32>) -> (u32, Option<u32>) {
    if mode == RATE_CONTROL_UNCONSTRAINED_VBR {
        (
            RATE_CONTROL_PEAK_CONSTRAINED_VBR,
            Some(bitrate.saturating_mul(PEAK_RATIO)),
        )
    } else {
        (mode, max_bitrate)
    }
}

/// The peak bitrate that goes with a new mean, for a session created with `first_mean` and
/// `first_peak`: the same multiple of the mean, so the burst bound follows the rate up and down.
pub fn scaled_peak(mean: u32, first_mean: u32, first_peak: u32) -> u32 {
    if first_mean == 0 {
        return first_peak.max(mean);
    }
    let peak = u64::from(mean) * u64::from(first_peak) / u64::from(first_mean);
    // A peak is never below its mean.
    u32::try_from(peak).unwrap_or(u32::MAX).max(mean)
}

/// Whether, going from `old_mean` to `new_mean`, the peak is set before the mean: when the rate
/// rises, so the mean never passes the peak; when it falls the mean goes first, for the same
/// reason. Either way the pair the encoder holds is valid after each of the two steps.
pub fn peak_before_mean(old_mean: u32, new_mean: u32) -> bool {
    new_mean > old_mean
}

/// The mean to set when the rate rises to `mean`: as asked, unless the session has a peak
/// (`old_peak`, the one in effect) that could not be moved up first (`peak_moved` false); then
/// no higher than that peak, so the encoder never holds a mean above its peak.
pub fn mean_under_peak(mean: u32, old_peak: Option<u32>, peak_moved: bool) -> u32 {
    match old_peak {
        Some(peak) if !peak_moved => mean.min(peak),
        _ => mean,
    }
}

/// The mean and peak bitrate a session's encoder holds: the values it was last set to that it
/// took, not the ones last asked for. `peak` is `None` for a session without a peak.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateInEffect {
    pub mean: u32,
    pub peak: Option<u32>,
}

/// Which value one step of a rate change sets: `AVEncCommonMeanBitRate` or
/// `AVEncCommonMaxBitRate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateValue {
    Mean,
    Peak,
}

/// One rate change, from the pair in effect (`now`) to the mean `mean` and, for a session with a
/// peak, the peak `peak` that goes with it. `set` sets one value on the encoder and says whether
/// the encoder took it. Returns the pair in effect afterwards, counting only what was taken.
///
/// A rising mean moves the peak first; if the peak is refused the mean is held at the peak in
/// effect (`mean_under_peak`). A falling (or equal) mean goes first, and the peak follows only
/// when the mean was taken: lowering the peak under a mean the encoder still holds would leave
/// it with a mean above its peak.
pub fn change_rate(
    now: RateInEffect,
    mean: u32,
    peak: Option<u32>,
    mut set: impl FnMut(RateValue, u32) -> bool,
) -> RateInEffect {
    let mut after = now;
    if peak_before_mean(now.mean, mean) {
        let peak_moved = match peak {
            Some(p) => {
                let taken = set(RateValue::Peak, p);
                if taken {
                    after.peak = Some(p);
                }
                taken
            }
            None => true,
        };
        let held = mean_under_peak(mean, now.peak, peak_moved);
        if set(RateValue::Mean, held) {
            after.mean = held;
        }
    } else if set(RateValue::Mean, mean) {
        after.mean = mean;
        if let Some(p) = peak
            && set(RateValue::Peak, p)
        {
            after.peak = Some(p);
        }
    }
    after
}

/// Why a hardware encoder was not created, from the `HRESULT` of the failed call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareFailure {
    /// The encoder cannot do this stream at all: not implemented, not registered, or it refused
    /// the types (H.264 at this size and rate from NV12). Trying again changes nothing.
    NotAvailable,
    /// The GPU device was removed, reset or hung: no encoder of any kind helps until the
    /// device is rebuilt.
    DeviceLost,
    /// Anything else: an encoder that exists failed to start (out of memory, a session limit
    /// while an earlier session is still closing, a driver error). It may work a moment later.
    Transient,
}

/// `HRESULT`s that mean "this encoder cannot do it": `E_NOTIMPL`, `E_NOINTERFACE`,
/// `CLASS_E_CLASSNOTAVAILABLE`, `REGDB_E_CLASSNOTREG`, `ERROR_NOT_SUPPORTED`,
/// `DXGI_ERROR_UNSUPPORTED`, and Media Foundation's `MF_E_INVALIDMEDIATYPE`,
/// `MF_E_NO_MORE_TYPES`, `MF_E_UNSUPPORTED_SERVICE`, `MF_E_INVALIDTYPE`, `MF_E_NOT_FOUND`,
/// `MF_E_NOT_AVAILABLE`, `MF_E_ATTRIBUTENOTFOUND`, `MF_E_UNSUPPORTED_FORMAT`,
/// `MF_E_TOPO_CODEC_NOT_FOUND`, `MF_E_TRANSFORM_TYPE_NOT_SET` and `MF_E_UNSUPPORTED_D3D_TYPE`.
///
/// `E_INVALIDARG` is not one of them: drivers also return it when a start-up fails for a reason
/// that passes, and it is counted as transient (a retry, then a stopgap that tries hardware
/// again later) rather than as a reason to stay on the CPU.
const NOT_AVAILABLE: [u32; 17] = [
    0x8000_4001,
    0x8000_4002,
    0x8004_0111,
    0x8004_0154,
    0x8007_0032,
    0x887A_0004,
    0xC00D_36B4,
    0xC00D_36B9,
    0xC00D_36BA,
    0xC00D_36BD,
    0xC00D_36D5,
    0xC00D_36D6,
    0xC00D_36E6,
    0xC00D_3E98,
    0xC00D_5212,
    0xC00D_6D60,
    0xC00D_6D76,
];

/// `DXGI_ERROR_DEVICE_HUNG`, `_REMOVED`, `_RESET` and `D3DDDIERR_DEVICEREMOVED`.
const DEVICE_LOST: [u32; 4] = [0x887A_0006, 0x887A_0005, 0x887A_0007, 0x8876_0870];

const fn listed(codes: &[u32], hresult: u32) -> bool {
    let mut i = 0;
    while i < codes.len() {
        if codes[i] == hresult {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether `hresult` is one of the "this encoder cannot do it" codes.
pub const fn is_not_available_code(hresult: u32) -> bool {
    listed(&NOT_AVAILABLE, hresult)
}

/// Whether `hresult` is one of the "the device is gone" codes.
pub const fn is_device_lost_code(hresult: u32) -> bool {
    listed(&DEVICE_LOST, hresult)
}

/// The kind of failure an `HRESULT` from creating or configuring a hardware encoder is. A code
/// that is not known to mean "cannot" counts as transient, so a failure never moves a stream to
/// the CPU for good by mistake.
pub fn classify_hardware_error(hresult: u32) -> HardwareFailure {
    if is_device_lost_code(hresult) {
        HardwareFailure::DeviceLost
    } else if is_not_available_code(hresult) {
        HardwareFailure::NotAvailable
    } else {
        HardwareFailure::Transient
    }
}

/// Why a session is on the software encoder: what became of the hardware encoders. Reported in
/// the session's `EncoderSetup::hardware_skipped`, for a host to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HardwareSkip {
    /// Hardware encoders were left out on purpose ([`EncoderChoice::Software`]).
    Forced,
    /// The adapter has no hardware H.264 encoder: none listed, none registered.
    NoneListed,
    /// Every hardware encoder said it cannot do this stream ([`HardwareFailure::NotAvailable`]).
    NotAvailable,
    /// A hardware encoder that exists failed to start, and failed again when tried once more
    /// after the sessions still closing had been waited for. The software session is then a
    /// stopgap: it ends itself after [`hardware_retry_delay`], so the stream's rebuild tries
    /// hardware first again.
    Failed,
}

impl HardwareSkip {
    /// The reason in words, for a note.
    pub fn reason(self) -> &'static str {
        match self {
            HardwareSkip::Forced => "hardware encoders were left out on request",
            HardwareSkip::NoneListed => "the adapter has no hardware H.264 encoder",
            HardwareSkip::NotAvailable => "every hardware encoder refused this stream's format",
            HardwareSkip::Failed => {
                "a hardware encoder failed to start, twice: a stopgap that ends itself so that \
                 hardware is tried again"
            }
        }
    }
}

/// The first wait before a stopgap software session ([`HardwareSkip::Failed`]) ends itself so
/// the stream rebuilds it and tries hardware again; each stopgap in a row waits twice as long,
/// up to [`MAX_HARDWARE_RETRY_SECS`].
pub const FIRST_HARDWARE_RETRY_SECS: u64 = 15;
pub const MAX_HARDWARE_RETRY_SECS: u64 = 240;

/// How long the stopgap session that follows `stopgaps` earlier ones in a row (0 for the first)
/// runs before it ends itself. Never shorter than the first wait, which is longer than the
/// stream's window for counting rebuilds (more than three in 10 s fail the stream), so these
/// retries alone can never fail a stream.
pub fn hardware_retry_delay(stopgaps: u32) -> Duration {
    let secs = FIRST_HARDWARE_RETRY_SECS
        .checked_shl(stopgaps.min(16))
        .unwrap_or(MAX_HARDWARE_RETRY_SECS)
        .min(MAX_HARDWARE_RETRY_SECS);
    Duration::from_secs(secs)
}

/// What follows the hardware encoders all failing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterHardware {
    /// The software encoder, for this reason.
    Software(HardwareSkip),
    /// A failure that may pass: wait for the sessions still closing and try hardware once more.
    RetryHardware,
    /// The device is gone: report that, and create nothing.
    DeviceLost,
}

/// Decides what follows from the `HRESULT`s of every hardware attempt of one round (the
/// enumeration's, if it failed, and each candidate's), none of which gave an encoder.
/// `retried`: this was the second round.
///
/// No failure at all means no candidate. Only "cannot" answers mean hardware is not available,
/// and the software encoder is used at once. A lost device is reported as it is. Anything else
/// is tried once more, and only if that fails too does the software encoder step in, so a host
/// is not left without a picture.
pub fn after_hardware(hresults: &[u32], retried: bool) -> AfterHardware {
    let kinds = || hresults.iter().map(|code| classify_hardware_error(*code));
    if hresults.is_empty() {
        AfterHardware::Software(HardwareSkip::NoneListed)
    } else if kinds().any(|kind| kind == HardwareFailure::DeviceLost) {
        AfterHardware::DeviceLost
    } else if kinds().all(|kind| kind == HardwareFailure::NotAvailable) {
        AfterHardware::Software(HardwareSkip::NotAvailable)
    } else if retried {
        AfterHardware::Software(HardwareSkip::Failed)
    } else {
        AfterHardware::RetryHardware
    }
}

/// What a create keeps of its time for the software encoder, after the hardware encoders: the
/// stream waits only so long for a create (`StreamTimings::create_bound_ns`), and a session that
/// arrives later is thrown away, so a second hardware round must not eat into this.
pub const SOFTWARE_CREATE_RESERVE: Duration = Duration::from_millis(500);

/// Whether a second round of hardware encoders fits in what is left of a create's time (`left`,
/// after the first round, which took `first_round`), and if so how long to wait for closing
/// sessions before it (at most `max_wait`). The second round is counted as taking up to twice as
/// long as the first, and [`SOFTWARE_CREATE_RESERVE`] is kept for the software encoder after it.
/// `None`: no time for it (a slow first round, or little time left), so the software stopgap
/// comes at once rather than late.
pub fn hardware_retry_wait(
    left: Duration,
    first_round: Duration,
    max_wait: Duration,
) -> Option<Duration> {
    let spare = left
        .checked_sub(SOFTWARE_CREATE_RESERVE)?
        .checked_sub(first_round.saturating_mul(2))?;
    Some(spare.min(max_wait))
}

/// Whether the second round of hardware encoders may try one more candidate with `left` of the
/// create's time: only while more than [`SOFTWARE_CREATE_RESERVE`] is left.
pub fn time_for_another_candidate(left: Duration) -> bool {
    left > SOFTWARE_CREATE_RESERVE
}

/// Bytes of an NV12 picture with no padding: the luma plane, then the interleaved chroma plane.
pub fn nv12_len(width: u32, height: u32) -> usize {
    (width as usize) * (height as usize) * 3 / 2
}

/// Bytes a mapped NV12 texture must have for [`pack_nv12`]: `height` luma rows and `height / 2`
/// chroma rows, each `pitch` bytes apart, the last one `width` bytes long.
pub fn mapped_nv12_len(pitch: usize, width: u32, height: u32) -> usize {
    let rows = (height as usize) + (height as usize) / 2;
    match rows {
        0 => 0,
        rows => pitch * (rows - 1) + width as usize,
    }
}

/// Packs a mapped NV12 texture (`src`: rows `pitch` bytes apart, the chroma plane right after
/// the luma plane's `height` rows) into `dst` with no padding between rows, the layout the
/// encoder takes in a memory buffer. One copy of the picture; a single `memcpy` when the texture
/// has no padding. Returns false, copying nothing, when a size does not fit: an odd or empty
/// picture, a pitch below the width, or a slice that is too short.
pub fn pack_nv12(src: &[u8], pitch: usize, width: u32, height: u32, dst: &mut [u8]) -> bool {
    let (w, len) = (width as usize, nv12_len(width, height));
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return false;
    }
    if pitch < w || src.len() < mapped_nv12_len(pitch, width, height) || dst.len() < len {
        return false;
    }
    if pitch == w {
        dst[..len].copy_from_slice(&src[..len]);
        return true;
    }
    for (to, from) in dst[..len].chunks_exact_mut(w).zip(src.chunks(pitch)) {
        to.copy_from_slice(&from[..w]);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const E_NOTIMPL: u32 = 0x8000_4001;
    const E_FAIL: u32 = 0x8000_4005;
    const E_OUTOFMEMORY: u32 = 0x8007_000E;
    const MF_E_INVALIDMEDIATYPE: u32 = 0xC00D_36B4;
    const MF_E_HW_MFT_FAILED_START_STREAMING: u32 = 0xC00D_3704;
    const DXGI_ERROR_DEVICE_REMOVED: u32 = 0x887A_0005;

    #[test]
    fn hardware_errors_are_told_apart() {
        use HardwareFailure::{DeviceLost, NotAvailable, Transient};
        // "Cannot": not implemented, no such interface or class, the types refused.
        for code in [
            E_NOTIMPL,
            0x8000_4002,
            0x8004_0154,
            MF_E_INVALIDMEDIATYPE,
            0xC00D_36B9,
            0xC00D_5212,
            0xC00D_6D76,
        ] {
            assert_eq!(classify_hardware_error(code), NotAvailable, "{code:#x}");
        }
        // The device is gone.
        for code in [
            0x887A_0006,
            DXGI_ERROR_DEVICE_REMOVED,
            0x887A_0007,
            0x8876_0870,
        ] {
            assert_eq!(classify_hardware_error(code), DeviceLost, "{code:#x}");
        }
        // An encoder that exists failed: a generic failure, memory, a driver's start-up error,
        // access denied, an invalid argument (drivers use it for passing start-up failures too),
        // and any code nobody listed.
        for code in [
            E_FAIL,
            0x8007_0057,
            E_OUTOFMEMORY,
            MF_E_HW_MFT_FAILED_START_STREAMING,
            0x8007_0005,
            0xC00D_36BB,
            0xDEAD_BEEF,
        ] {
            assert_eq!(classify_hardware_error(code), Transient, "{code:#x}");
        }
    }

    #[test]
    fn software_follows_only_what_hardware_cannot_do() {
        use AfterHardware::{DeviceLost, RetryHardware, Software};
        // No hardware encoder at all, or only refusals: software at once, with the reason.
        assert_eq!(
            after_hardware(&[], false),
            Software(HardwareSkip::NoneListed)
        );
        assert_eq!(
            after_hardware(&[E_NOTIMPL, MF_E_INVALIDMEDIATYPE], false),
            Software(HardwareSkip::NotAvailable)
        );
        // A failure that may pass is tried again first, also beside a refusal.
        assert_eq!(after_hardware(&[E_FAIL], false), RetryHardware);
        assert_eq!(
            after_hardware(&[E_NOTIMPL, MF_E_HW_MFT_FAILED_START_STREAMING], false),
            RetryHardware
        );
        // It failed again: software, marked as a stopgap, so no host is left without a picture.
        assert_eq!(
            after_hardware(&[E_OUTOFMEMORY], true),
            Software(HardwareSkip::Failed)
        );
        // The second round can also settle it the other way.
        assert_eq!(
            after_hardware(&[E_NOTIMPL], true),
            Software(HardwareSkip::NotAvailable)
        );
        // A lost device is never answered with another encoder.
        for retried in [false, true] {
            assert_eq!(
                after_hardware(&[E_FAIL, DXGI_ERROR_DEVICE_REMOVED], retried),
                DeviceLost
            );
        }
        for skip in [
            HardwareSkip::Forced,
            HardwareSkip::NoneListed,
            HardwareSkip::NotAvailable,
            HardwareSkip::Failed,
        ] {
            assert!(!skip.reason().is_empty());
        }
    }

    #[test]
    fn a_second_hardware_round_only_when_it_fits_the_create_bound() {
        let ms = Duration::from_millis;
        let wait = ms(750);
        // The stream's 3 s, a quick first round: the full wait, and time to spare.
        assert_eq!(hardware_retry_wait(ms(2_900), ms(100), wait), Some(wait));
        // Less time: the wait shrinks to what is left after the reserve and a second round.
        assert_eq!(hardware_retry_wait(ms(1_500), ms(300), wait), Some(ms(400)));
        // A driver that takes about 1 s to fail: no second round, the software encoder at once,
        // inside the bound (1 s spent, 2 s left, 2.5 s needed for a retry and the reserve).
        assert_eq!(hardware_retry_wait(ms(2_000), ms(1_000), wait), None);
        // Nothing left, or less than the reserve.
        assert_eq!(hardware_retry_wait(ms(0), ms(0), wait), None);
        assert_eq!(hardware_retry_wait(ms(400), ms(0), wait), None);
        assert_eq!(
            hardware_retry_wait(Duration::MAX, Duration::MAX, wait),
            None
        );
        // Whatever the timings, the retry, its wait and the reserve fit in what was left.
        for left in (0..4_000).step_by(50).map(ms) {
            for first in (0..2_000).step_by(50).map(ms) {
                if let Some(w) = hardware_retry_wait(left, first, wait) {
                    assert!(w <= wait);
                    assert!(w + first * 2 + SOFTWARE_CREATE_RESERVE <= left);
                }
            }
        }
        // Candidates of the second round stop while the reserve is still there.
        assert!(time_for_another_candidate(ms(501)));
        assert!(!time_for_another_candidate(SOFTWARE_CREATE_RESERVE));
        assert!(!time_for_another_candidate(ms(0)));
    }

    #[test]
    fn a_stopgap_waits_longer_each_time_and_never_fails_a_stream() {
        let secs = |n| hardware_retry_delay(n).as_secs();
        assert_eq!(
            [secs(0), secs(1), secs(2), secs(3), secs(4), secs(5)],
            [15, 30, 60, 120, 240, 240]
        );
        assert_eq!(secs(u32::MAX), MAX_HARDWARE_RETRY_SECS);
        // The stream fails on more than three rebuilds in 10 s: one every 15 s or more is safe.
        assert!((0..40).all(|n| secs(n) > 10));
    }

    #[test]
    fn the_peak_follows_the_mean() {
        // Twice the mean stays twice the mean, up and down.
        assert_eq!(scaled_peak(8_000_000, 4_000_000, 8_000_000), 16_000_000);
        assert_eq!(scaled_peak(1_000_000, 4_000_000, 8_000_000), 2_000_000);
        // Another multiple (the bench's --peak 3), and no overflow.
        assert_eq!(scaled_peak(2_000_000, 4_000_000, 12_000_000), 6_000_000);
        assert_eq!(scaled_peak(u32::MAX, 4_000_000, 8_000_000), u32::MAX);
        // Never below the mean, whatever the first pair was.
        assert_eq!(scaled_peak(5_000_000, 4_000_000, 2_000_000), 5_000_000);
        assert_eq!(scaled_peak(5_000_000, 0, 1_000_000), 5_000_000);
        // Rising: the peak first. Falling or equal: the mean first.
        assert!(peak_before_mean(4_000_000, 8_000_000));
        assert!(!peak_before_mean(8_000_000, 4_000_000));
        assert!(!peak_before_mean(4_000_000, 4_000_000));
    }

    #[test]
    fn a_peak_that_would_not_move_holds_the_mean() {
        // Moved: the mean as asked.
        assert_eq!(
            mean_under_peak(12_000_000, Some(8_000_000), true),
            12_000_000
        );
        // Refused: no higher than the peak in effect, and lower asks are untouched.
        assert_eq!(
            mean_under_peak(12_000_000, Some(8_000_000), false),
            8_000_000
        );
        assert_eq!(
            mean_under_peak(6_000_000, Some(8_000_000), false),
            6_000_000
        );
        // No peak (unconstrained VBR, CBR): nothing to stay under.
        assert_eq!(mean_under_peak(12_000_000, None, false), 12_000_000);
    }

    #[test]
    fn each_step_of_a_rate_change_keeps_the_mean_under_the_peak() {
        for (old, new) in [(4_000_000u32, 12_000_000u32), (12_000_000, 1_000_000)] {
            let (old_peak, new_peak) = (old * 2, scaled_peak(new, old, old * 2));
            // The pair after the first step.
            let (mean, peak) = if peak_before_mean(old, new) {
                (old, new_peak)
            } else {
                (new, old_peak)
            };
            assert!(mean <= peak, "{old} -> {new}");
            assert!(new <= new_peak);
        }
    }

    /// Runs `change_rate` on an encoder that refuses the values `refuses` says, returning the
    /// pair in effect, the steps asked for in order, and whether the encoder held a mean above
    /// its peak at any step.
    fn change_on(
        now: RateInEffect,
        mean: u32,
        peak: Option<u32>,
        mut refuses: impl FnMut(RateValue, u32) -> bool,
    ) -> (RateInEffect, Vec<(RateValue, u32)>, bool) {
        let mut held = now;
        let mut steps = Vec::new();
        let mut inverted = false;
        let after = change_rate(now, mean, peak, |value, v| {
            steps.push((value, v));
            if refuses(value, v) {
                return false;
            }
            match value {
                RateValue::Mean => held.mean = v,
                RateValue::Peak => held.peak = Some(v),
            }
            inverted |= held.peak.is_some_and(|p| held.mean > p);
            true
        });
        assert_eq!(
            after, held,
            "the pair returned is the pair the encoder holds"
        );
        (after, steps, inverted)
    }

    const M: u32 = 1_000_000;

    #[test]
    fn a_rate_change_that_is_taken_moves_both_values() {
        use RateValue::{Mean, Peak};
        let now = RateInEffect {
            mean: 4 * M,
            peak: Some(8 * M),
        };
        let (after, steps, inverted) = change_on(now, 12 * M, Some(24 * M), |_, _| false);
        assert_eq!(steps, [(Peak, 24 * M), (Mean, 12 * M)]);
        assert_eq!(after.mean, 12 * M);
        assert_eq!(after.peak, Some(24 * M));
        assert!(!inverted);
        let (after, steps, inverted) = change_on(after, 2 * M, Some(4 * M), |_, _| false);
        assert_eq!(steps, [(Mean, 2 * M), (Peak, 4 * M)]);
        assert_eq!(after.peak, Some(4 * M));
        assert!(!inverted);
        // A session without a peak sets the mean alone.
        let plain = RateInEffect {
            mean: 4 * M,
            peak: None,
        };
        let (after, steps, _) = change_on(plain, 6 * M, None, |_, _| false);
        assert_eq!(steps, [(Mean, 6 * M)]);
        assert_eq!(
            after,
            RateInEffect {
                mean: 6 * M,
                peak: None
            }
        );
    }

    #[test]
    fn a_falling_mean_that_is_refused_leaves_the_peak_alone() {
        // Mean 8M, peak 16M, asked 2M: the mean is refused. Lowering the peak to 4M anyway would
        // leave the encoder at a mean of 8M over a peak of 4M.
        let now = RateInEffect {
            mean: 8 * M,
            peak: Some(16 * M),
        };
        let (after, steps, inverted) =
            change_on(now, 2 * M, Some(4 * M), |value, _| value == RateValue::Mean);
        assert_eq!(steps, [(RateValue::Mean, 2 * M)]);
        assert_eq!(after, now);
        assert!(!inverted);
        // The mean taken and the peak refused: a lower mean under the old peak, still valid.
        let (after, _, inverted) =
            change_on(now, 2 * M, Some(4 * M), |value, _| value == RateValue::Peak);
        assert_eq!(
            after,
            RateInEffect {
                mean: 2 * M,
                peak: Some(16 * M)
            }
        );
        assert!(!inverted);
    }

    #[test]
    fn a_held_mean_is_what_the_next_change_starts_from() {
        // Mean 4M, peak 8M, asked 12M with a peak of 24M that is refused: the mean is held at 8M.
        let now = RateInEffect {
            mean: 4 * M,
            peak: Some(8 * M),
        };
        let refuse_peaks = |value, _| value == RateValue::Peak;
        let (after, _, inverted) = change_on(now, 12 * M, Some(24 * M), refuse_peaks);
        assert_eq!(
            after,
            RateInEffect {
                mean: 8 * M,
                peak: Some(8 * M)
            }
        );
        assert!(!inverted);
        // The next rise starts from what is in effect (8M under 8M), not from the 12M asked: a
        // refused peak again holds the mean at 8M, not at the 24M the 12M would have implied.
        let (next, steps, inverted) = change_on(after, 16 * M, Some(32 * M), refuse_peaks);
        assert_eq!(steps, [(RateValue::Peak, 32 * M), (RateValue::Mean, 8 * M)]);
        assert_eq!(next, after);
        assert!(!inverted);
        // And a fall from the held mean goes mean first, as a fall should.
        let (_, steps, inverted) = change_on(after, 6 * M, Some(12 * M), |_, _| false);
        assert_eq!(steps[0], (RateValue::Mean, 6 * M));
        assert!(!inverted);
    }

    #[test]
    fn no_refusal_pattern_leaves_a_mean_above_its_peak() {
        let rates = [M, 2 * M, 4 * M, 8 * M, 12 * M, 16 * M];
        // Every pattern of refusals over two steps, from every start, to every rate.
        for &from in &rates {
            for &to in &rates {
                for pattern in 0..4u32 {
                    let now = RateInEffect {
                        mean: from,
                        peak: Some(from * 2),
                    };
                    let mut step = 0;
                    let (after, _, inverted) = change_on(now, to, Some(to * 2), |_, _| {
                        step += 1;
                        pattern & (1 << (step - 1)) != 0
                    });
                    assert!(!inverted, "{from} -> {to}, refusals {pattern:#b}");
                    assert!(after.peak.is_some_and(|p| after.mean <= p));
                }
            }
        }
    }

    #[test]
    fn the_order_ends_in_software() {
        let all = order(vec!["gpu", "direct"], vec!["cpu"], EncoderChoice::Auto);
        assert_eq!(all, ["gpu", "direct", "cpu"]);
        assert_eq!(all.last(), Some(&"cpu"));
    }

    #[test]
    fn no_hardware_leaves_the_software_encoder() {
        assert_eq!(order(vec![], vec!["cpu"], EncoderChoice::Auto), ["cpu"]);
        // A computer with neither has nothing to try.
        assert!(order::<&str>(vec![], vec![], EncoderChoice::Auto).is_empty());
    }

    #[test]
    fn a_forced_tier_leaves_the_other_out() {
        assert_eq!(
            order(vec!["gpu"], vec!["cpu"], EncoderChoice::Software),
            ["cpu"]
        );
        assert_eq!(
            order(vec!["gpu"], vec!["cpu"], EncoderChoice::Hardware),
            ["gpu"]
        );
        assert!(order(vec![], vec!["cpu"], EncoderChoice::Hardware).is_empty());
        assert_eq!(EncoderChoice::default(), EncoderChoice::Auto);
    }

    #[test]
    fn the_ceiling_is_1080p30_in_either_orientation() {
        assert!(!above_ceiling(1920, 1080, 30));
        assert!(!above_ceiling(1080, 1920, 30));
        assert!(!above_ceiling(1280, 720, 24));
        // Two bounds, each on its own: fewer pixels do not buy a higher rate.
        assert!(above_ceiling(1280, 720, 60));
        assert!(above_ceiling(1920, 1080, 60));
        assert!(above_ceiling(2560, 1440, 30));
        assert!(above_ceiling(3840, 2160, 15));
    }

    #[test]
    fn worker_threads_leave_half_the_processors() {
        assert_eq!(worker_threads(0), 1);
        assert_eq!(worker_threads(1), 1);
        assert_eq!(worker_threads(2), 1);
        assert_eq!(worker_threads(4), 2);
        assert_eq!(worker_threads(6), 3);
        assert_eq!(worker_threads(8), 4);
        assert_eq!(worker_threads(64), MAX_WORKER_THREADS);
        assert_eq!(worker_threads(usize::MAX), MAX_WORKER_THREADS);
    }

    #[test]
    fn unconstrained_vbr_becomes_peak_constrained() {
        assert_eq!(rate_control(2, 4_000_000, None), (1, Some(8_000_000)));
        assert_eq!(rate_control(2, u32::MAX, None), (1, Some(u32::MAX)));
        // What the bench asks for by name is kept.
        assert_eq!(rate_control(0, 4_000_000, None), (0, None));
        assert_eq!(
            rate_control(1, 4_000_000, Some(12_000_000)),
            (1, Some(12_000_000))
        );
        assert_eq!(rate_control(4, 4_000_000, None), (4, None));
    }

    /// A 4x2 picture as a texture maps it: rows `pitch` apart, padding marked 0xee.
    fn mapped(pitch: usize) -> Vec<u8> {
        let rows: [[u8; 4]; 3] = [[1, 2, 3, 4], [5, 6, 7, 8], [9, 10, 11, 12]];
        let mut out = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            out.extend_from_slice(row);
            if i + 1 < rows.len() {
                out.resize(out.len() + pitch - 4, 0xee);
            }
        }
        out
    }

    #[test]
    fn packing_drops_the_row_padding() {
        let expected: Vec<u8> = (1..=12).collect();
        for pitch in [4, 6, 64] {
            let src = mapped(pitch);
            assert_eq!(src.len(), mapped_nv12_len(pitch, 4, 2));
            let mut dst = vec![0u8; nv12_len(4, 2)];
            assert!(pack_nv12(&src, pitch, 4, 2, &mut dst), "pitch {pitch}");
            assert_eq!(dst, expected, "pitch {pitch}");
        }
    }

    #[test]
    fn packing_refuses_sizes_that_do_not_fit() {
        let src = mapped(6);
        let mut dst = vec![0u8; 12];
        // A pitch below the width, a short source, a short destination, odd and empty pictures.
        assert!(!pack_nv12(&src, 3, 4, 2, &mut dst));
        assert!(!pack_nv12(&src[..src.len() - 1], 6, 4, 2, &mut dst));
        assert!(!pack_nv12(&src, 6, 4, 2, &mut dst[..11]));
        assert!(!pack_nv12(&src, 6, 3, 2, &mut dst));
        assert!(!pack_nv12(&src, 6, 4, 3, &mut dst));
        assert!(!pack_nv12(&src, 6, 0, 2, &mut dst));
        assert!(!pack_nv12(&src, 6, 4, 0, &mut dst));
        assert_eq!(dst, vec![0u8; 12]);
        assert_eq!(mapped_nv12_len(6, 4, 0), 0);
    }
}
