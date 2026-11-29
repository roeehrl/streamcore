//! The rules of the software H.264 encoder, the last fallback after every hardware encoder
//! (design doc 4.2), kept apart from Media Foundation so they are tested anywhere: where it comes
//! in the order, the ceiling a host should plan within, how it is set up for interactive use, and
//! how a frame read back from the GPU is packed for it.
//!
//! The encoder is Microsoft's own H.264 encoder MFT, which runs on the CPU, is synchronous and
//! takes NV12 in system memory. Every frame costs a GPU-to-CPU readback and a CPU encode, so a
//! host that gets it (`EncoderCaps::hardware == false`) plans a smaller, slower stream.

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

/// Whether a session asks for more than the advertised ceiling: more pixels per second than
/// 1920x1080 at 30 (either orientation), or a higher frame rate.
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
