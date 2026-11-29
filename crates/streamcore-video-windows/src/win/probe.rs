//! Encoder probe (design doc 3.3, 4.2): creates the adapter's H.264 MFT (the first that
//! configures: a hardware one, else the software encoder), feeds it
//! one frame at a time and waits after each for output, so `min_inputs_before_output` (which sets
//! the permit target) is the number of inputs it took to get the first access unit; then times
//! `ProcessInput` -> `ProcessOutput` with one frame in flight. Runs on its own thread with blocking
//! waits: it is not a stream executor.

use super::sys::com::{Apartment, MediaFoundation, now_ns};
use super::sys::d3d::Gpu;
use super::sys::mf::{Encoder, MfEvent, Params, RATE_CONTROL_VBR, h264_candidates};
use super::{Error, err, os_build};
use crate::clock::ns_to_hundred_ns;
use crate::h264::annexb::{NAL_SPS, find};
use crate::h264::sps;
use crate::mft::permit_target;
use crate::model::ProbeReport;
use crate::stats::summarize_ns;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};

const MAX_INPUTS: u64 = 8;
const TIMED_FRAMES: usize = 120;
const GAP_FRAMES: usize = 40;

/// `--gap`: spaced frames, optionally with the last one re-encoded in between.
#[derive(Clone, Copy, Debug)]
pub struct Gap {
    pub every: Duration,
    pub keep_warm: Option<Duration>,
    /// Re-encode on a second encoder session of this size (its output discarded) instead of
    /// the timed one, as a stream would to keep the GPU busy without sending anything.
    pub warm_session: Option<(u32, u32)>,
}

fn test_frame(gpu: &Gpu, w: u32, h: u32, shade: u32) -> Result<ID3D11Texture2D, Error> {
    let mut data = vec![128u8; (w * h * 3 / 2) as usize];
    for y in 0..h {
        for x in 0..w {
            data[(y * w + x) as usize] = (16 + (x + y + shade * 37) % 200) as u8;
        }
    }
    gpu.create_nv12(w, h, D3D11_BIND_RENDER_TARGET, Some(&data))
        .map_err(err("NV12 test frame"))
}

/// Waits for the next event, up to `timeout`.
fn next(rx: &Receiver<MfEvent>, timeout: Duration) -> Option<MfEvent> {
    rx.recv_timeout(timeout).ok()
}

struct Feeder<'a> {
    encoder: &'a Encoder,
    frames: &'a [ID3D11Texture2D],
    credits: u32,
    fed: u64,
    /// The picture last fed.
    picture: u64,
    duration: i64,
}

impl Feeder<'_> {
    /// Waits for a credit and feeds the next frame; returns `ProcessInput`'s return time.
    fn feed(&mut self, rx: &Receiver<MfEvent>, report: &mut ProbeReport) -> Option<u64> {
        self.feed_frame(rx, report, false)
    }

    /// As `feed`; `repeat` feeds the previous frame's picture again (a still screen).
    fn feed_frame(
        &mut self,
        rx: &Receiver<MfEvent>,
        report: &mut ProbeReport,
        repeat: bool,
    ) -> Option<u64> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.credits == 0 {
            match next(rx, deadline.saturating_duration_since(Instant::now()))? {
                MfEvent::NeedInput => self.credits += 1,
                MfEvent::Failed(f) => report.errors.push(f.message),
                _ => {}
            }
        }
        let len = self.frames.len() as u64;
        let index = if repeat {
            self.picture
        } else {
            self.picture = (self.picture + 1) % len;
            self.picture
        };
        let frame = &self.frames[index as usize];
        let sample = self
            .encoder
            .sample(frame, self.fed as i64 * self.duration, self.duration)
            .ok()?;
        if self.fed == 0 {
            let _ = self.encoder.force_keyframe();
        }
        if let Err(e) = self.encoder.process_input(&sample) {
            report.errors.push(format!("ProcessInput: {e}"));
            return None;
        }
        self.credits -= 1;
        self.fed += 1;
        Some(now_ns())
    }

    /// Waits up to `timeout` for an output, counting credits that arrive meanwhile.
    fn output(
        &mut self,
        rx: &Receiver<MfEvent>,
        timeout: Duration,
        report: &mut ProbeReport,
    ) -> Option<(u64, Vec<u8>)> {
        let deadline = Instant::now() + timeout;
        loop {
            match next(rx, deadline.saturating_duration_since(Instant::now()))? {
                MfEvent::NeedInput => self.credits += 1,
                MfEvent::Output(o) => return Some((o.h4_ns, o.bytes)),
                MfEvent::Failed(f) => report.errors.push(f.message),
                _ => {}
            }
        }
    }
}

/// The encoder's events on a channel, pumped by their own thread.
fn spawn_events(
    encoder: &Encoder,
) -> Result<(Receiver<MfEvent>, std::thread::JoinHandle<()>), Error> {
    let pump = encoder.event_pump();
    let (tx, rx) = channel();
    let events = std::thread::Builder::new()
        .name("mft-events".into())
        .spawn(move || {
            let _apartment = Apartment::mta();
            loop {
                let ev = pump.next();
                let end = matches!(ev, MfEvent::Shutdown | MfEvent::Failed(_));
                if tx.send(ev).is_err() || end {
                    break;
                }
            }
        })
        .map_err(err("spawn event thread"))?;
    Ok((rx, events))
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    luid: u64,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u64,
    rate_control: u32,
    peak: Option<f64>,
    gap: Option<Gap>,
) -> Result<ProbeReport, Error> {
    let params = Params {
        width,
        height,
        fps,
        bitrate: u32::try_from(bitrate).unwrap_or(u32::MAX),
        rate_control,
        max_bitrate: peak.map(|k| (bitrate as f64 * k).min(f64::from(u32::MAX)) as u32),
    };
    probe(luid, params, gap, true)
}

/// How many inputs the adapter's H.264 encoder (the one a stream would get: the first hardware
/// encoder that configures, else the software encoder) takes before its first output, fed one
/// at a time at this size and rate: the figure [`MfEncoderFactory::new`] takes and a stream's
/// permit target follows ([`plan_permits`]). `Ok(None)` when the encoder gave no output within
/// eight inputs.
///
/// It is the first step of the bench's probe and nothing more: one encoder session with a
/// stream's settings (unconstrained VBR), a few generated frames, no timing run. It starts
/// Media Foundation for its own duration, so it needs nothing set up.
///
/// It blocks while the encoder is created and until its first output (at most eight inputs,
/// 300 ms waited after each), on the calling thread and one helper. The calling thread joins
/// the multithreaded apartment for the call, so a thread already in a single-threaded
/// apartment gets an error: call it on a plain worker thread, never on a stream's executor,
/// and before the stream's own encoder exists (some drivers limit encoder sessions per
/// process).
///
/// [`MfEncoderFactory::new`]: super::encoder::MfEncoderFactory::new
/// [`plan_permits`]: super::encoder::plan_permits
pub fn inputs_before_first_output(
    luid: u64,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u64,
) -> Result<Option<u64>, Error> {
    // As `win::run`: COM first, Media Foundation inside it, and so shut down before COM is
    // left. The probe joins the same apartment again on this thread, which only counts.
    let _apartment = Apartment::mta().map_err(err("CoInitializeEx"))?;
    let _mf = MediaFoundation::start().map_err(err("MFStartup"))?;
    let params = Params {
        width,
        height,
        fps,
        bitrate: u32::try_from(bitrate).unwrap_or(u32::MAX),
        rate_control: RATE_CONTROL_VBR,
        max_bitrate: None,
    };
    Ok(probe(luid, params, None, false)?.min_inputs_before_output)
}

/// The probe. `timed`: after the first output, also time frames one in flight (and `gap`'s
/// spaced frames); without it the session ends at the first output.
fn probe(luid: u64, params: Params, gap: Option<Gap>, timed: bool) -> Result<ProbeReport, Error> {
    let (width, height, fps) = (params.width, params.height, params.fps);
    let _apartment = Apartment::mta().map_err(err("CoInitializeEx"))?;
    let gpu = Gpu::create(Some(luid)).map_err(err("D3D11 device"))?;
    let candidates = h264_candidates(luid, gpu.vendor_id());
    if candidates.is_empty() {
        return Err("no H.264 encoder MFT for this adapter".into());
    }
    // The first that configures: a directly created candidate may not take NV12 -> H.264.
    let mut failures = Vec::new();
    let encoder = candidates
        .iter()
        .find_map(|c| {
            Encoder::create(c, &gpu, &params)
                .map_err(|e| failures.push(format!("{}: {e}", c.info.name)))
                .ok()
        })
        .ok_or_else(|| format!("create encoder: {}", failures.join("; ")))?;
    let mut report = ProbeReport {
        os_build: os_build(),
        adapter: gpu.name.clone(),
        encoder: encoder.setup.clone(),
        ..ProbeReport::default()
    };
    let (rx, events) = spawn_events(&encoder)?;
    let frames = (0..3)
        .map(|i| test_frame(&gpu, width, height, i))
        .collect::<Result<Vec<_>, _>>()?;
    let mut feeder = Feeder {
        encoder: &encoder,
        frames: &frames,
        credits: 0,
        fed: 0,
        picture: 2, // so the first frame fed is picture 0
        duration: ns_to_hundred_ns(1_000_000_000 / u64::from(fps.max(1))),
    };
    // Patient: one input, then wait for output before the next.
    let started = now_ns();
    while feeder.fed < MAX_INPUTS {
        if feeder.feed(&rx, &mut report).is_none() {
            break;
        }
        if let Some((h4, bytes)) = feeder.output(&rx, Duration::from_millis(300), &mut report) {
            report.min_inputs_before_output = Some(feeder.fed);
            report.first_output_ms = Some((h4.saturating_sub(started)) as f64 / 1e6);
            report.sps = find(&bytes, NAL_SPS).and_then(sps::parse);
            break;
        }
    }
    // One in flight: ProcessInput -> ProcessOutput.
    let mut encode = Vec::new();
    if timed && report.min_inputs_before_output == Some(1) {
        for _ in 0..TIMED_FRAMES {
            let Some(h3) = feeder.feed(&rx, &mut report) else {
                break;
            };
            match feeder.output(&rx, Duration::from_millis(500), &mut report) {
                Some((h4, _)) => encode.push(h4.saturating_sub(h3)),
                None => break,
            }
        }
    }
    report.encode_ms = (!encode.is_empty()).then(|| summarize_ns(&encode));
    // Spaced frames: each a new picture `gap.every` after the last, the encoder otherwise idle
    // or (keep-warm) re-encoding the last picture every period in between.
    if let (Some(gap), Some(_)) = (gap, report.encode_ms.as_ref()) {
        // The second session, when asked for: its own encoder, events and one still picture.
        let warm = match gap.warm_session.filter(|_| gap.keep_warm.is_some()) {
            Some((w, h)) => {
                let warm_params = Params {
                    width: w,
                    height: h,
                    ..params
                };
                // Its own device: a second session on the timed one's device stalled in testing.
                let warm_gpu = Gpu::create(Some(luid)).map_err(err("keep-warm D3D11 device"))?;
                // A fresh activation object: activating the timed one's again returns its MFT.
                let fresh = h264_candidates(luid, warm_gpu.vendor_id());
                let warm_candidate = fresh.first().ok_or("no second H.264 MFT")?;
                let encoder = Encoder::create(warm_candidate, &warm_gpu, &warm_params)
                    .map_err(err("create keep-warm encoder"))?;
                let (rx, events) = spawn_events(&encoder)?;
                let frames = vec![test_frame(&warm_gpu, w, h, 0)?];
                Some((encoder, rx, events, frames, warm_gpu))
            }
            None => None,
        };
        let mut warm_feeder = warm.as_ref().map(|(encoder, rx, _, frames, _)| {
            (
                Feeder {
                    encoder,
                    frames,
                    credits: 0,
                    fed: 0,
                    picture: 0,
                    duration: feeder.duration,
                },
                rx,
            )
        });
        let (mut spaced, mut fill) = (Vec::new(), Vec::new());
        let (mut spaced_bytes, mut fill_bytes) = (0usize, 0usize);
        'frames: for _ in 0..GAP_FRAMES {
            let due = Instant::now() + gap.every;
            if let Some(period) = gap.keep_warm {
                let mut next = Instant::now() + period;
                while next + period / 2 < due {
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                    let (f, r) = match warm_feeder.as_mut() {
                        Some((f, r)) => (f, *r),
                        None => (&mut feeder, &rx),
                    };
                    let Some(h3) = f.feed_frame(r, &mut report, true) else {
                        break 'frames;
                    };
                    match f.output(r, Duration::from_millis(500), &mut report) {
                        Some((h4, bytes)) => {
                            fill.push(h4.saturating_sub(h3));
                            fill_bytes += bytes.len();
                        }
                        None => break 'frames,
                    }
                    next += period;
                }
            }
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            let Some(h3) = feeder.feed(&rx, &mut report) else {
                break;
            };
            match feeder.output(&rx, Duration::from_millis(500), &mut report) {
                Some((h4, bytes)) => {
                    spaced.push(h4.saturating_sub(h3));
                    spaced_bytes += bytes.len();
                }
                None => break,
            }
        }
        if let Some((encoder, _, events, _, _gpu)) = warm {
            report.warm_session = gap.warm_session;
            encoder.shutdown();
            let _ = events.join();
        }
        report.gap_bytes_avg = (!spaced.is_empty()).then(|| spaced_bytes / spaced.len());
        report.fill_bytes_avg = (!fill.is_empty()).then(|| fill_bytes / fill.len());
        report.gap_ms = Some(gap.every.as_millis() as u32);
        report.keep_warm_ms = gap.keep_warm.map(|p| p.as_secs_f64() * 1e3);
        report.gap_encode_ms = (!spaced.is_empty()).then(|| summarize_ns(&spaced));
        report.fill_encode_ms = (!fill.is_empty()).then(|| summarize_ns(&fill));
    }
    report.permit_target = permit_target(report.min_inputs_before_output);
    encoder.shutdown();
    let _ = events.join();
    Ok(report)
}

pub fn print(r: &ProbeReport) {
    println!("OS build {}  adapter {}", r.os_build, r.adapter);
    println!("timer {:?}", r.timer);
    let e = &r.encoder;
    println!(
        "encoder {} ({}), async {}, D3D11-aware {}, low latency confirmed {}, provides samples {}",
        e.name,
        if e.hardware { "hardware" } else { "software" },
        e.asynchronous,
        e.d3d11_aware,
        e.low_latency_confirmed,
        e.provides_output_samples
    );
    for s in &e.settings {
        println!(
            "  {:30} requested {:>10}  {:10} readback {}",
            s.name,
            s.requested,
            s.status,
            s.readback.as_deref().unwrap_or("-")
        );
    }
    println!(
        "min_inputs_before_output {:?} -> permit target {}  first output after {:?} ms",
        r.min_inputs_before_output, r.permit_target, r.first_output_ms
    );
    if let Some(s) = &r.encode_ms {
        println!(
            "encode (one in flight) n {}  p50 {:.3}  p95 {:.3}  p99 {:.3}  max {:.3} ms",
            s.n, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
        );
    }
    if let Some(s) = &r.gap_encode_ms {
        println!(
            "encode, frames {} ms apart{}: n {}  p50 {:.3}  p95 {:.3}  p99 {:.3}  max {:.3} ms",
            r.gap_ms.unwrap_or(0),
            r.keep_warm_ms
                .map(|ms| match r.warm_session {
                    Some((w, h)) => format!(", a {w}x{h} second session encoding every {ms:.1} ms"),
                    None => format!(", last frame re-encoded every {ms:.1} ms"),
                })
                .unwrap_or_default(),
            s.n,
            s.p50_ms,
            s.p95_ms,
            s.p99_ms,
            s.max_ms
        );
    }
    if let Some(s) = &r.fill_encode_ms {
        println!(
            "encode, re-encoded fill frames: n {}  p50 {:.3}  p95 {:.3}  p99 {:.3}  max {:.3} ms",
            s.n, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
        );
    }
    if let (Some(g), f) = (r.gap_bytes_avg, r.fill_bytes_avg) {
        println!(
            "bytes per frame: spaced {g}{}",
            f.map(|f| format!(", fill {f}")).unwrap_or_default()
        );
    }
    if let Some(s) = &r.sps {
        println!(
            "SPS profile {} level {} {}x{} zero-reorder declared {} VUI {:?}",
            s.profile_idc,
            s.level_idc,
            s.width,
            s.height,
            s.declares_zero_reorder(),
            s.vui
        );
    }
    for n in &e.notes {
        println!("note: {n}");
    }
    for e in r.errors.iter().take(20) {
        println!("error: {e}");
    }
}
