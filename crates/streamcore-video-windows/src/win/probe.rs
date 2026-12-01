//! Encoder probe (design doc 3.3, 4.2): creates the adapter's H.264 MFT as a stream's create
//! does (`create_h264`: the first hardware encoder that configures, else the software encoder,
//! for the reason it reports), feeds it one frame at a time and waits after each for output, so
//! `min_inputs_before_output` (which sets the permit target) is the number of inputs it took to
//! get the first access unit; then times `ProcessInput` -> `ProcessOutput` with one frame in
//! flight. `--set-rate` then changes the bitrate once and reads the mean and peak back, and
//! `--drain` feeds frames back to back and drains them. Runs on its own thread with blocking
//! waits: it is not a stream executor.

use super::sys::com::{Apartment, MediaFoundation, now_ns};
use super::sys::d3d::Gpu;
use super::sys::mf::{Encoder, MfEvent, Params, RATE_CONTROL_VBR, create_h264, h264_candidates};
use super::{Error, err, os_build};
use crate::clock::ns_to_hundred_ns;
use crate::h264::annexb::{NAL_SPS, find};
use crate::h264::sps;
use crate::mft::permit_target;
use crate::model::{DrainReport, ProbeReport, RateChange};
use crate::stats::summarize_ns;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use streamcore_video::StreamTimings;
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};

const MAX_INPUTS: u64 = 8;
const TIMED_FRAMES: usize = 120;
const GAP_FRAMES: usize = 40;
/// Frames timed after `--set-rate`, and frames fed back to back before `--drain`'s drain.
const RATE_FRAMES: usize = 60;
const DRAIN_FRAMES: u64 = 3;

/// The probe's optional steps after the timed frames.
#[derive(Clone, Copy, Debug, Default)]
pub struct Steps {
    /// `--set-rate BPS`: change the mean bitrate once (the peak moves with it), read both back
    /// and encode more frames at the new rate.
    pub set_rate: Option<u64>,
    /// `--drain`: feed frames without waiting for their output, then drain the encoder.
    pub drain: bool,
}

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
    /// A synchronous MFT's bitrate change, reported by its pump.
    rate: Option<RateChange>,
    /// Drains that completed.
    drains: u64,
    /// Outputs that arrived while waiting for a credit.
    early: Vec<(u64, Vec<u8>, bool)>,
}

impl Feeder<'_> {
    /// Events other than credits and outputs: failures, notes, rate changes, drains.
    fn other(&mut self, event: MfEvent, report: &mut ProbeReport) {
        match event {
            MfEvent::Failed(f) => report.errors.push(f.message),
            MfEvent::Note(note) => report.errors.push(format!("note: {note}")),
            MfEvent::Rate(change) => self.rate = Some(change),
            MfEvent::DrainComplete => self.drains += 1,
            _ => {}
        }
    }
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
                MfEvent::Output(o) => self.early.push((o.h4_ns, o.bytes, o.keyframe)),
                other => self.other(other, report),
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

    /// Feeds the last picture again and waits for its output: the encode time and its size.
    fn refeed(&mut self, rx: &Receiver<MfEvent>, report: &mut ProbeReport) -> Option<(u64, usize)> {
        let h3 = self.feed_frame(rx, report, true)?;
        let (h4, bytes) = self.output(rx, Duration::from_millis(500), report)?;
        Some((h4.saturating_sub(h3), bytes.len()))
    }

    /// Waits up to `timeout` for an output, counting credits that arrive meanwhile.
    fn output(
        &mut self,
        rx: &Receiver<MfEvent>,
        timeout: Duration,
        report: &mut ProbeReport,
    ) -> Option<(u64, Vec<u8>)> {
        self.output_key(rx, timeout, report)
            .map(|(h4, bytes, _)| (h4, bytes))
    }

    /// As `output`, with the output's keyframe flag.
    fn output_key(
        &mut self,
        rx: &Receiver<MfEvent>,
        timeout: Duration,
        report: &mut ProbeReport,
    ) -> Option<(u64, Vec<u8>, bool)> {
        if !self.early.is_empty() {
            return Some(self.early.remove(0));
        }
        let deadline = Instant::now() + timeout;
        loop {
            match next(rx, deadline.saturating_duration_since(Instant::now()))? {
                MfEvent::NeedInput => self.credits += 1,
                MfEvent::Output(o) => return Some((o.h4_ns, o.bytes, o.keyframe)),
                other => self.other(other, report),
            }
        }
    }

    /// Waits up to `timeout` for anything the pump reports that is not a credit or an output,
    /// until `done` says so; outputs are counted in `outputs`.
    fn wait_for(
        &mut self,
        rx: &Receiver<MfEvent>,
        timeout: Duration,
        report: &mut ProbeReport,
        outputs: &mut u64,
        done: impl Fn(&Self) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while !done(self) {
            match next(rx, deadline.saturating_duration_since(Instant::now())) {
                Some(MfEvent::NeedInput) => self.credits += 1,
                Some(MfEvent::Output(_)) => *outputs += 1,
                Some(other) => self.other(other, report),
                None => return false,
            }
        }
        true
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
    steps: Steps,
) -> Result<ProbeReport, Error> {
    let params = Params {
        width,
        height,
        fps,
        bitrate: u32::try_from(bitrate).unwrap_or(u32::MAX),
        rate_control,
        max_bitrate: peak.map(|k| (bitrate as f64 * k).min(f64::from(u32::MAX)) as u32),
    };
    probe(luid, params, gap, Some(steps))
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
    Ok(probe(luid, params, None, None)?.min_inputs_before_output)
}

/// The probe. `steps`: after the first output, also time frames one in flight (and `gap`'s
/// spaced frames, and the steps asked for); without it the session ends at the first output.
fn probe(
    luid: u64,
    params: Params,
    gap: Option<Gap>,
    steps: Option<Steps>,
) -> Result<ProbeReport, Error> {
    let timed = steps.is_some();
    let (width, height, fps) = (params.width, params.height, params.fps);
    let _apartment = Apartment::mta().map_err(err("CoInitializeEx"))?;
    let gpu = Gpu::create(Some(luid)).map_err(err("D3D11 device"))?;
    // As a stream's create: hardware first, the software encoder only for a stated reason. No
    // session of this process is closing here, so the retry needs no wait; the stream's
    // default bound on a create applies.
    let bound = Duration::from_nanos(StreamTimings::default().create_bound_ns);
    let created = create_h264(
        &gpu,
        &params,
        Instant::now() + bound,
        Duration::ZERO,
        &|_| {},
    );
    if created.device_lost {
        return Err(format!(
            "create encoder: the device was lost ({})",
            created.errors.join("; ")
        ));
    }
    let encoder = created
        .encoder
        .map_err(|e| format!("create encoder: {e} ({})", created.errors.join("; ")))?;
    let mut report = ProbeReport {
        os_build: os_build(),
        adapter: gpu.name.clone(),
        encoder: encoder.setup.clone(),
        errors: created
            .errors
            .into_iter()
            .map(|e| format!("create: {e}"))
            .collect(),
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
        rate: None,
        drains: 0,
        early: Vec::new(),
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
    let (mut timed_bytes, mut keyframes) = (0usize, 0u64);
    if timed && report.min_inputs_before_output == Some(1) {
        for _ in 0..TIMED_FRAMES {
            let Some(h3) = feeder.feed(&rx, &mut report) else {
                break;
            };
            match feeder.output_key(&rx, Duration::from_millis(500), &mut report) {
                Some((h4, bytes, key)) => {
                    encode.push(h4.saturating_sub(h3));
                    timed_bytes += bytes.len();
                    keyframes += u64::from(key);
                }
                None => break,
            }
        }
    }
    report.encode_ms = (!encode.is_empty()).then(|| summarize_ns(&encode));
    if !encode.is_empty() {
        report.timed_keyframes = Some(keyframes);
        report.bytes_avg_before_rate_change = Some(timed_bytes / encode.len());
    }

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
                // The keep-warm session is the first listed candidate, as before `create_h264`.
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
                    rate: None,
                    drains: 0,
                    early: Vec::new(),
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
                    // Two calls, not one on a shared binding: the timed feeder outlives the
                    // second session's.
                    let filled = match warm_feeder.as_mut() {
                        Some((f, r)) => f.refeed(r, &mut report),
                        None => feeder.refeed(&rx, &mut report),
                    };
                    let Some((ns, bytes)) = filled else {
                        break 'frames;
                    };
                    fill.push(ns);
                    fill_bytes += bytes;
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
    // Last, so the measurements above are at the first rate, and nothing is fed after a drain.
    let steps = steps.unwrap_or_default();
    if let (Some(bps), Some(_)) = (steps.set_rate, report.encode_ms.as_ref()) {
        set_rate(&encoder, &rx, &mut feeder, &mut report, bps);
    }
    if steps.drain && report.encode_ms.is_some() {
        drain(&encoder, &rx, &mut feeder, &mut report);
    }
    report.permit_target = permit_target(report.min_inputs_before_output);
    encoder.shutdown();
    let _ = events.join();
    Ok(report)
}

/// `--set-rate`: changes the bitrate once on the running session, reads it back (for the
/// software encoder its pump reports the change before the next frame), then encodes
/// `RATE_FRAMES` more frames at the new rate.
fn set_rate(
    encoder: &Encoder,
    rx: &Receiver<MfEvent>,
    feeder: &mut Feeder,
    report: &mut ProbeReport,
    bps: u64,
) {
    let asked = u32::try_from(bps).unwrap_or(u32::MAX);
    if let Err(e) = encoder.set_bitrate(asked) {
        report.errors.push(format!("set_bitrate {asked}: {e}"));
    }
    let change = match encoder.last_rate() {
        Some(change) => Some(change),
        None => {
            // A synchronous MFT: the change is made on its pump thread, which reports it.
            let mut outputs = 0;
            feeder.wait_for(rx, Duration::from_secs(2), report, &mut outputs, |f| {
                f.rate.is_some()
            });
            feeder.rate.take()
        }
    };
    if change.is_none() {
        report
            .errors
            .push("set_bitrate: no readback of the change arrived".into());
    }
    report.rate_change = change;
    let (mut bytes, mut n) = (0usize, 0usize);
    for _ in 0..RATE_FRAMES {
        if feeder.feed(rx, report).is_none() {
            break;
        }
        match feeder.output(rx, Duration::from_millis(500), report) {
            Some((_, b)) => {
                bytes += b.len();
                n += 1;
            }
            None => break,
        }
    }
    report.bytes_avg_after_rate_change = (n > 0).then(|| bytes / n);
}

/// `--drain`: feeds `DRAIN_FRAMES` frames as fast as the encoder takes them, without waiting
/// for their output, then drains it, counting the outputs before and after the drain request.
fn drain(encoder: &Encoder, rx: &Receiver<MfEvent>, feeder: &mut Feeder, report: &mut ProbeReport) {
    let mut d = DrainReport::default();
    let drains_before = feeder.drains;
    // Outputs still queued from the steps before do not count.
    while let Ok(event) = rx.try_recv() {
        match event {
            MfEvent::NeedInput => feeder.credits += 1,
            MfEvent::Output(_) => {}
            other => feeder.other(other, report),
        }
    }
    feeder.early.clear();
    for _ in 0..DRAIN_FRAMES {
        if feeder.feed(rx, report).is_none() {
            break;
        }
        d.inputs += 1;
    }
    d.outputs_before = feeder.early.len() as u64;
    feeder.early.clear();
    let asked = Instant::now();
    match encoder.drain() {
        Ok(()) => {
            let mut outputs = 0;
            d.complete = feeder.wait_for(rx, Duration::from_secs(2), report, &mut outputs, |f| {
                f.drains > drains_before
            });
            d.outputs_after = outputs;
            d.ms = d.complete.then(|| asked.elapsed().as_secs_f64() * 1e3);
        }
        Err(e) => report.errors.push(format!("drain: {e}")),
    }
    report.drain = Some(d);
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
    match e.hardware_skipped {
        Some(skip) => println!("hardware skipped: {skip:?} ({})", skip.reason()),
        None if e.hardware => println!("hardware skipped: no (a hardware session)"),
        None => {}
    }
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
    if let Some(k) = r.timed_keyframes {
        println!("keyframes among the timed frames: {k}");
    }
    if let Some(c) = &r.rate_change {
        println!(
            "rate change: mean {} -> readback {}  peak {} -> readback {}{}",
            c.mean,
            c.mean_readback.as_deref().unwrap_or("-"),
            c.peak.map_or("-".into(), |p| p.to_string()),
            c.peak_readback.as_deref().unwrap_or("-"),
            if c.refused.is_empty() {
                String::new()
            } else {
                format!("  REFUSED: {}", c.refused.join("; "))
            }
        );
    }
    if r.rate_change.is_some() || r.bytes_avg_after_rate_change.is_some() {
        println!(
            "bytes per frame: before the rate change {:?}, after {:?}",
            r.bytes_avg_before_rate_change, r.bytes_avg_after_rate_change
        );
    }
    if let Some(d) = &r.drain {
        println!(
            "drain: {} inputs fed back to back, {} outputs before the drain, {} after, complete {}{}, every frame out {}",
            d.inputs,
            d.outputs_before,
            d.outputs_after,
            d.complete,
            d.ms.map(|ms| format!(" after {ms:.1} ms"))
                .unwrap_or_default(),
            d.outputs_before + d.outputs_after == d.inputs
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
