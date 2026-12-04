//! P5's first piece of the Windows video host (design doc `docs/STREAMCORE-VIDEO.md`, 4.2): a
//! GPU-resident capture -> convert -> hardware-encode path behind the `streamcore-video` traits,
//! and a bench that drives it through a real [`streamcore_video::StreamController`] and reports
//! per-stage timings (9.2) on the QPC clock.
//!
//! Two features, both off by default, both for Windows (elsewhere they build only the portable
//! modules):
//!
//! - `backends`: the backends below, for a host that streams. No bench binary, no command
//!   line, no adapter report.
//! - `bench`: `backends` and the measurement pieces (`win::bench`, `win::report`, `win::diag`
//!   and the `streamcore-video-windows-bench` binary).
//!
//! With `backends` on Windows, `win` provides:
//!
//! - `win::queue::ExecutorThread`: the stream's `SerialQueue`, one thread (STA, MMCSS "Capture")
//!   that pumps a `DispatcherQueue`, so the WGC frame pool created on it fires `FrameArrived` on
//!   the executor (3.5, 4.2);
//! - `win::capture::WgcCapture`: `CaptureBackend` over Windows Graphics Capture on the encoder's
//!   adapter, for a display, a region of one, or one window (`CaptureTarget::Window`, named by
//!   the native window id of [`window`]); a display WGC cannot capture moves to DXGI Desktop
//!   Duplication, and then to GDI, on a thread of its own (`win::fallback`, by the rules of
//!   [`capture_fallback`]);
//! - `win::convert::VpConverter`: `Converter`, BGRA -> NV12 at the target size with
//!   `ID3D11VideoProcessor`, fenced with an `ID3D11Fence`;
//! - `win::encoder::MfEncoderFactory`: `EncoderFactory` and `StreamEncoder` over the Media
//!   Foundation hardware H.264 MFT (`MFTEnum2` per adapter LUID, asynchronous events, low-latency
//!   attributes), with Annex-B -> AVCC, avcC and the SPS VUI normaliser on the output thread;
//!   where no hardware encoder configures, over Microsoft's software H.264 MFT, fed frames read
//!   back from the GPU ([`software`]);
//! - `win::probe::inputs_before_first_output`: the figure the encoder factory and the permit
//!   target take, read from a short encoder session (`win::probe::run` is the bench's full
//!   probe);
//! - `win::sys`: the safe wrappers the backends are built on (the D3D11 device and adapter
//!   enumeration, COM apartments, Media Foundation start-up, the timer period).
//!
//! With `bench`, also the bench binary `streamcore-video-windows-bench` (`report`, `probe`,
//! `encoders`, `bench`) and what it runs.
//!
//! The portable modules (statistics, the trace recorder, slot ids, the MFT bookkeeping, H.264
//! helpers, the converter's crop maths, window capture's id and size rules, the power-throttling
//! masks, the frame-counter barcode, the adapter policy, the software encoder's rules, the
//! capture fallback's rules, the pointer drawing and the report model) build and are tested on
//! every platform.

pub mod barcode;
pub mod capture_fallback;
pub mod cli;
pub mod clock;
pub mod geometry;
pub mod h264;
pub mod mft;
pub mod model;
pub mod pointer;
pub mod policy;
pub mod slots;
pub mod software;
pub mod stats;
pub mod trace;
pub mod window;

#[cfg(all(windows, feature = "backends"))]
pub mod win;
