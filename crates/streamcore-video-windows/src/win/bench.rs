//! The bench: one stream through a real `StreamController` on the Windows backends, with the
//! recorder collecting per-stage stamps.
//!
//! Synthetic mode opens a topmost window over the whole monitor that draws a frame-counter
//! barcode (and, with `--pace MS`, flips its colour) at known QPC times; the converter reads the
//! barcode back from every converted frame, so each submitted frame is matched to the moment its
//! content was drawn, and capture -> encoded is timed without a client. Desktop mode captures
//! the desktop as it is (WGC delivers a frame only when something changes). `--window TITLE`
//! captures one window as it is, through `CaptureTarget::Window`: its notes say which window,
//! its frame bounds beside the capture item's size, every layout the capture reported when the
//! window changed size, how many frames were delivered while a size settled or dropped while
//! the window was minimized, and a closed window ends the run with `source gone: Closed`.
//! `--capture`, `--fail-wgc` and `--fail-dxgi` choose a display's capture method or make WGC or
//! Desktop Duplication fail, and the report says which method the stream used (`capture ...`).

use super::capture::{SDR_DESKTOP, WgcCapture};
use super::convert::{Strip, VpConverter};
use super::encoder::{MfEncoderFactory, plan_permits};
use super::queue::ExecutorThread;
use super::surfaces::Surfaces;
use super::sys::com::now_ns;
use super::sys::d3d::{Gpu, OutputDesc, enumerate_adapters};
use super::sys::hwnd;
use super::sys::window::{Pace as WindowPace, Strip as WindowStrip, Synthetic};
use super::{Error, err, os_build, probe, sizes};
use crate::barcode;
use crate::cli::{Mode, Options, Pace, Size};
use crate::model::{BenchReport, SyntheticResult};
use crate::trace::{FrameTrace, Recorder, summarize_stages};
use crate::window::{find_title, native_id_from_handle, rect_size};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use streamcore_video::{
    CaptureSpec, CaptureTarget, Codec, ColorMapping, ColorRequest, ConvertPath, CursorMode,
    ObserverJob, ObserverQueue, OnSourceGone, PixelFormat, RecoveryStep, SinkPolicy,
    StreamController, StreamMode, StreamParts, StreamPlan, StreamPort, VideoOutput,
};

/// The bench has no link: its `VideoSink` discards every frame (counted written at once), so
/// H5 and the sink's figures are not measured and the report says so instead of printing them.
const SINK_NOT_MEASURED: &str = "sink: discard (not measured)";

struct Observer(Mutex<mpsc::Sender<ObserverJob>>);

impl ObserverQueue for Observer {
    fn post(&self, job: ObserverJob) {
        let _ = self.0.lock().unwrap_or_else(|p| p.into_inner()).send(job);
    }
}

const STRIP: WindowStrip = WindowStrip {
    x: 16,
    y: 16,
    width: 0,
    height: 48,
};

/// The window `--window` chose.
pub struct Window {
    handle: isize,
    pub title: String,
}

/// The front-most shown window whose title contains `needle`, ignoring case.
pub fn find_window(needle: &str) -> Result<Window, Error> {
    let windows = hwnd::titled_windows();
    let index =
        find_title(windows.iter().map(|(_, title)| title.as_str()), needle).ok_or_else(|| {
            let titles: Vec<&str> = windows.iter().map(|(_, title)| title.as_str()).collect();
            format!("no shown window has {needle:?} in its title; the titles are: {titles:?}")
        })?;
    let (handle, title) = windows[index].clone();
    Ok(Window { handle, title })
}

/// The index (as `--monitor` counts) of the display most of the window is on.
pub fn window_monitor(window: &Window) -> Option<u32> {
    let monitor = hwnd::monitor(window.handle);
    enumerate_adapters()
        .ok()?
        .iter()
        .flat_map(|a| a.outputs.iter())
        .position(|o| o.hmonitor == monitor)
        .map(|i| i as u32)
}

/// Where the window is, for a note.
fn window_place(window: &Window) -> String {
    match hwnd::frame_bounds(window.handle) {
        Some(b) => {
            let (w, h) = rect_size(b);
            format!(
                "frame bounds {w}x{h} at ({}, {}), minimized {}",
                b[0],
                b[1],
                hwnd::is_minimized(window.handle)
            )
        }
        None => format!("no frame bounds (exists {})", hwnd::exists(window.handle)),
    }
}

/// A capture size and an encode size, each width by height.
type Sizes = ((u32, u32), (u32, u32));

/// The capture size of a window (its frame bounds) and the encode size for `size`. A minimized
/// window has no size to read: the run then needs `--size`, starts with no picture, and shows
/// what the capture does when the window is restored.
fn window_sizes(window: &Window, size: Size) -> Result<Sizes, Error> {
    if hwnd::is_minimized(window.handle) {
        return match size {
            Size::Fixed(w, h) => Ok(((w, h), (w, h))),
            Size::Native => Err(format!(
                "window {:?} is minimized: restore it, or give --size WxH to start on it as it is",
                window.title
            )),
        };
    }
    let capture = hwnd::frame_bounds(window.handle)
        .map(rect_size)
        .filter(|(w, h)| *w >= 2 && *h >= 2)
        .ok_or_else(|| format!("window {:?} has no frame bounds", window.title))?;
    let encode = match size {
        Size::Native => (capture.0 & !1, capture.1 & !1),
        Size::Fixed(w, h) => (w, h),
    };
    Ok((capture, encode))
}

pub fn run(
    options: &Options,
    luid: u64,
    output: &OutputDesc,
    window: Option<&Window>,
) -> Result<BenchReport, Error> {
    let (capture_size, encode) = match window {
        Some(w) => window_sizes(w, options.size)?,
        None => sizes(output, options.size),
    };
    let bitrate = options.bitrate_for(encode.0, encode.1);
    let mut notes = Vec::new();
    let mut errors = Vec::new();
    if let Some(w) = window {
        // The capture item's size beside the frame bounds: the picture is the frame.
        let item = match hwnd::capture_item(w.handle).and_then(|item| item.Size()) {
            Ok(size) => format!("{}x{}", size.Width, size.Height),
            Err(e) => format!("unavailable ({e})"),
        };
        notes.push(format!(
            "window {:?} (native id {:#x}): {}, capture item {item}",
            w.title,
            native_id_from_handle(w.handle),
            window_place(w)
        ));
    }

    // The permit target comes from the encoder's min_inputs_before_output (3.3).
    let probe = probe::run(
        luid,
        encode.0,
        encode.1,
        options.fps,
        bitrate,
        options.rate_control,
        options.peak(),
        None,
        probe::Steps::default(),
    );
    let min_inputs = probe.as_ref().ok().and_then(|p| p.min_inputs_before_output);
    if let Err(e) = &probe {
        errors.push(format!("probe: {e}"));
    }
    let permits = options.permits.unwrap_or_else(|| plan_permits(min_inputs));
    // WGC buffers: the latest slot + the permits in flight (each keeps its capture lease until
    // its output) + one for WGC to write into.
    let buffers = options.buffers.unwrap_or(permits + 3);

    let gpu = Arc::new(Gpu::create(Some(luid)).map_err(err("D3D11 device"))?);
    let surfaces = Arc::new(Surfaces::default());
    let recorder = Arc::new(Recorder::default());
    let capture = WgcCapture::new(
        gpu.clone(),
        surfaces.clone(),
        Some(recorder.clone()),
        options.timer_period,
    )?;
    capture.set_capture_choice(options.capture);
    capture.inject_wgc_failure(options.fail_wgc);
    let converter = VpConverter::new(
        gpu.clone(),
        surfaces.clone(),
        Some(recorder.clone()),
        usize::from(permits) + 2,
        options.fps,
    )?;
    let factory = MfEncoderFactory::new(
        gpu.clone(),
        surfaces.clone(),
        converter.fence(),
        Some(recorder.clone()),
        min_inputs,
    );
    factory.set_rate_control(options.rate_control, options.peak());

    // Synthetic source over the whole monitor, its barcode read back after convert. A window
    // is captured as it is.
    let synthetic = options.mode == Mode::Synthetic && window.is_none();
    let source = if synthetic {
        let cell = ((capture_size.0 as i32 - 32) / barcode::CELLS as i32).clamp(4, 40);
        let strip = WindowStrip {
            width: cell * barcode::CELLS as i32,
            ..STRIP
        };
        let dest = VpConverter::dest(capture_size, encode);
        let sx = f64::from(dest.width) / f64::from(capture_size.0);
        let sy = f64::from(dest.height) / f64::from(capture_size.1);
        converter.set_readback(
            Strip {
                y: (dest.top + (f64::from(strip.y + strip.height / 2) * sy) as u32) & !1,
                x0: f64::from(dest.left) + f64::from(strip.x) * sx,
                width: f64::from(strip.width) * sx,
            },
            encode.0,
            8,
        )?;
        Some(Synthetic::start(
            (
                output.desktop[0],
                output.desktop[1],
                capture_size.0 as i32,
                capture_size.1 as i32,
            ),
            strip,
            match options.pace {
                Pace::Composition => WindowPace::EveryComposition,
                Pace::EveryMs(ms) => WindowPace::Every(ms),
            },
            options.text_content,
        ))
    } else {
        None
    };

    let executor = ExecutorThread::spawn()?;
    if let Some(e) = &executor.mmcss_error {
        notes.push(e.clone());
    }
    let port = StreamPort::new();
    executor.bind(port.clone());
    let (jobs_tx, jobs) = mpsc::channel();
    let mapping = ColorMapping {
        allow_p3: false,
        srgb_transfer_as_bt709: false,
    };
    let min_interval_ns = if options.min_update_interval {
        1_000_000_000 / u64::from(options.fps)
    } else {
        0
    };
    let parts = StreamParts {
        stream_id: 1,
        spec: CaptureSpec {
            target: match window {
                Some(w) => CaptureTarget::Window {
                    window_id: native_id_from_handle(w.handle),
                },
                None => CaptureTarget::Display {
                    display_id: options.monitor,
                },
            },
            mode: StreamMode::View,
            pixel_width: capture_size.0,
            pixel_height: capture_size.1,
            min_interval_ns,
            format: PixelFormat::Bgra,
            color: ColorRequest::Source,
            cursor: if options.cursor {
                CursorMode::Composited
            } else {
                CursorMode::Hidden
            },
            queue_depth: buffers,
            adapter_luid: None,
        },
        plan: StreamPlan {
            mode: StreamMode::View,
            codec: Codec::H264,
            encode_width: encode.0,
            encode_height: encode.1,
            fps: options.fps,
            bitrate_bps: bitrate,
            convert: ConvertPath::Convert,
            encoder_input: PixelFormat::Nv12,
            encoder: "Media Foundation H.264".into(),
            color_out: mapping.map(SDR_DESKTOP, PixelFormat::Bgra, PixelFormat::Nv12),
            color_mapping: mapping,
            extensions: Vec::new(),
            permit_target: permits,
            recovery: vec![RecoveryStep::Idr],
            on_source_gone: OnSourceGone::Fail,
            medium_cap_bps: None,
            adapter_luid: Some(luid),
            refresh_interval_ns: super::capture::refresh_interval_ns(output),
            // Keep-warm runs only with rate adaptation (6.3.1).
            pacing: match options.keep_warm_hold {
                Some(hold) => streamcore_video::PacingPolicy {
                    keep_warm_ms: hold,
                    ..streamcore_video::PacingPolicy::with_rate_adaptation()
                },
                None => streamcore_video::PacingPolicy::default(),
            },
        },
        port,
        queue: executor.queue(),
        capture: capture.clone(),
        converter: Some(converter.clone()),
        encoders: factory.clone(),
        output: VideoOutput::discard(SinkPolicy::default()),
        observer: Arc::new(Observer(Mutex::new(jobs_tx))),
        timings: None,
    };
    let controller = StreamController::new(parts).map_err(err("StreamController"))?;
    let started_at = now_ns();
    controller.start();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut started = false;
    while !started && Instant::now() < deadline {
        match jobs.recv_timeout(Duration::from_millis(100)) {
            Ok(ObserverJob::Started { info, .. }) => {
                notes.push(format!(
                    "started: {} (low latency {})",
                    info.name, info.low_latency
                ));
                started = true;
            }
            Ok(ObserverJob::OpResult { outcome, .. }) => notes.push(format!("start: {outcome:?}")),
            Ok(ObserverJob::Failed { code }) => {
                errors.push(format!("stream failed: {code}"));
                break;
            }
            Ok(other) => notes.push(format!("{other:?}")),
            Err(_) => {}
        }
    }
    if !started {
        errors.push("the stream did not start".into());
    }
    let measure_from = now_ns() + (options.warmup * 1e9) as u64;
    let end_at = measure_from + (options.seconds * 1e9) as u64;
    if started {
        match options.keep_warm_hold {
            // Someone drawing all along: input every 50 ms, as a pen reports far more often.
            Some(hold) => {
                notes.push(format!(
                    "keep-warm: hold {hold} ms, input simulated every 50 ms"
                ));
                while now_ns() < end_at {
                    controller.note_input();
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            None => std::thread::sleep(Duration::from_nanos(end_at.saturating_sub(now_ns()))),
        }
    }
    let stats = controller.stats();
    // Read while the capture still holds the timer period (nothing is held after close).
    let timer = super::timer_report(options.timer_period);
    let outcome = controller.close_and_wait(10_000);
    notes.push(format!("close: {outcome:?}"));
    drop(controller);
    let log = source.map(Synthetic::stop);
    executor.stop();
    converter.shutdown();
    while let Ok(job) = jobs.try_recv() {
        match job {
            ObserverJob::Failed { code } => errors.push(format!("stream failed: {code}")),
            ObserverJob::EncoderFailed { error } => errors.push(format!("encoder failed: {error}")),
            ObserverJob::LayoutChanged { layout, .. } => notes.push(format!("layout: {layout:?}")),
            ObserverJob::SourceGone { reason } => errors.push(format!("source gone: {reason:?}")),
            _ => {}
        }
    }
    // The closed stream dropped its encoders: wait until their MFTs are shut down and their
    // event threads joined, so the session counters below are final.
    if !factory.wait_sessions(Duration::from_secs(10)) {
        errors.push("encoder sessions still shutting down 10 s after close".into());
    }
    // A capture thread ends within its acquire slice of the stop; its last frame is released
    // by then.
    if !capture.wait_threads(Duration::from_secs(2)) {
        errors.push("capture thread still running 2 s after close".into());
    }
    let leaked = surfaces.len();
    if leaked > 0 {
        errors.push(format!("{leaked} surfaces still leased after close"));
    }
    notes.extend(capture.notes());
    if let Some(w) = window {
        notes.push(format!("window at the end: {}", window_place(w)));
        let c = capture.size_counts();
        notes.push(format!(
            "window sizes: pool resized {} times, {} frames delivered while a size settled, {} \
             dropped while minimized, {} dropped before the first size, next frame after the \
             last resize: {}",
            c.pool_resizes,
            c.frames_while_settling,
            c.frames_minimized,
            c.frames_unsized,
            match c.frame_after_resize_ns {
                Some(ns) => format!("{:.1} ms", ns as f64 / 1e6),
                None if c.pool_resizes == 0 => "no resize".into(),
                None => "none arrived".into(),
            }
        ));
    }
    if converter.copied_inputs() > 0 {
        notes.push(format!(
            "capture frames copied before convert: {}",
            converter.copied_inputs()
        ));
    }
    let session = factory.stats();
    errors.extend(session.errors.iter().cloned());
    // How the session was set up: which tier it is, and anything the encoder refused.
    if let Some(setup) = &session.setup {
        notes.extend(setup.notes.iter().map(|n| format!("encoder: {n}")));
        notes.push(match setup.hardware_skipped {
            Some(skip) => format!(
                "encoder tier: software, hardware skipped: {skip:?} ({})",
                skip.reason()
            ),
            None if setup.hardware => "encoder tier: hardware".into(),
            None => "encoder tier: software".into(),
        });
    }
    if let Some(c) = &session.rate {
        notes.push(format!(
            "last rate change: mean {} (readback {}), peak {} (readback {}), in effect {} / {}{}",
            c.mean,
            c.mean_readback.as_deref().unwrap_or("-"),
            c.peak.map_or("-".into(), |p| p.to_string()),
            c.peak_readback.as_deref().unwrap_or("-"),
            c.mean_in_effect,
            c.peak_in_effect.map_or("-".into(), |p| p.to_string()),
            if c.refused.is_empty() {
                String::new()
            } else {
                format!(", refused: {}", c.refused.join("; "))
            }
        ));
    }
    if session.busy > 0 || session.held > 0 {
        notes.push(format!(
            "encoder inputs held for NeedInput {}, refused busy {}",
            session.held, session.busy
        ));
    }
    notes.push(format!(
        "run started {:.1} s before measuring",
        (measure_from.saturating_sub(started_at)) as f64 / 1e9
    ));

    let frames = recorder.frames();
    let in_window = |t: &FrameTrace| t.h1.is_some_and(|h| (measure_from..=end_at).contains(&h));
    let mut measured: Vec<FrameTrace> = frames.iter().filter(|t| in_window(t)).cloned().collect();
    let seconds = (end_at - measure_from) as f64 / 1e9;

    let synthetic_result = match log {
        Some(Ok(log)) => Some(synthetic_analysis(
            &log,
            &mut measured,
            options,
            measure_from,
            end_at,
        )),
        Some(Err(e)) => {
            errors.push(format!("synthetic source: {e}"));
            None
        }
        None => None,
    };
    // A synthetic window redrawn on every composition is captured at about the refresh rate on
    // a lit screen; far below it the display is asleep (or the session not on the console) and
    // the run does not measure what it says. GDI copies the screen on the CPU, which may well be
    // the limit, so its rate is reported as it is.
    let fps_captured = recorder.captured_between(measure_from, end_at) as f64 / seconds;
    let in_effect = capture.last_in_effect();
    let on_cpu = in_effect.as_ref().is_some_and(|e| e.method.on_cpu());
    if synthetic && options.pace == Pace::Composition && !on_cpu {
        let expected = output
            .refresh_hz
            .unwrap_or(60.0)
            .min(f64::from(options.fps));
        if fps_captured < expected / 2.0 {
            errors.push(format!(
                "captured {fps_captured:.1} fps of an expected ~{expected:.0}: is the display asleep?"
            ));
        }
    }
    let count = |f: &dyn Fn(&FrameTrace) -> bool| measured.iter().filter(|t| f(t)).count() as u64;
    let encoded_bytes: usize = measured.iter().filter_map(|t| t.bytes).sum();
    let mut sizes: Vec<usize> = measured.iter().filter_map(|t| t.bytes).collect();
    sizes.sort_unstable();
    let frame_kb = (!sizes.is_empty()).then(|| {
        let at = |q: f64| sizes[((sizes.len() - 1) as f64 * q).round() as usize] as f64 / 1e3;
        [at(0.5), at(0.95), at(0.99), at(1.0)]
    });
    let snapshot = stats;
    let stream: BTreeMap<String, u64> = [
        ("frames_received", snapshot.frames_received),
        ("frames_replaced", snapshot.frames_replaced),
        ("submitted", snapshot.submitted),
        ("encoded", snapshot.encoded),
        ("encoder_drops", snapshot.encoder_drops),
        ("keep_warm_repeats", snapshot.keep_warm_repeats),
        ("packets_sent", snapshot.packets_sent),
        ("packets_refused", snapshot.packets_refused),
        ("recoveries", snapshot.recoveries),
        ("encoders_created", snapshot.encoders_created),
        ("invalidate_timeouts", snapshot.invalidate_timeouts),
        ("create_timeouts", snapshot.create_timeouts),
        ("stale_events", snapshot.stale_events),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    Ok(BenchReport {
        os_build: os_build(),
        mode: match (window, synthetic) {
            (Some(_), _) => "window",
            (None, true) => "synthetic",
            (None, false) => "desktop",
        }
        .into(),
        adapter: gpu.name.clone(),
        monitor: options.monitor,
        window: window.map(|w| w.title.clone()),
        capture_size: [capture_size.0, capture_size.1],
        encode_size: [encode.0, encode.1],
        fps_target: options.fps,
        refresh_hz: output.refresh_hz,
        seconds,
        warmup_seconds: options.warmup,
        bitrate,
        permit_target: permits,
        pool_buffers: buffers,
        min_update_interval_set: min_interval_ns > 0,
        timer,
        capture: in_effect,
        encoder: session.setup.clone().unwrap_or_default(),
        min_inputs_before_output_probe: min_inputs,
        inputs_before_first_output: session.inputs_before_first_output,
        max_frames_in_encoder: Some(session.max_in_encoder),
        fps_captured,
        fps_submitted: count(&|t| t.h3.is_some()) as f64 / seconds,
        fps_encoded: count(&|t| t.h4.is_some()) as f64 / seconds,
        // The discard sink stamps no H5: nothing sent is measured.
        fps_sent: None,
        counts: recorder.counts(),
        stream,
        stages: summarize_stages(measured.iter()),
        r1_late_sends: None,
        synthetic: synthetic_result,
        encoded_mbps: encoded_bytes as f64 * 8.0 / 1e6 / seconds,
        rate_control: options.rate_control,
        peak_ratio: options.peak(),
        frame_kb,
        frame_budget_kb: bitrate as f64 / f64::from(options.fps.max(1)) / 8.0 / 1e3,
        keyframes: count(&|t| t.keyframe),
        sps: session.sps.clone(),
        vui_normalized: session.vui_normalized,
        errors,
        notes,
    })
}

/// Matches each submitted frame to the draw time of the counter it shows first, and counts
/// counters skipped and frames repeated.
fn synthetic_analysis(
    log: &[(u32, u64)],
    measured: &mut [FrameTrace],
    options: &Options,
    from: u64,
    to: u64,
) -> SyntheticResult {
    let draw: HashMap<u32, u64> = log.iter().map(|(c, t)| (*c & 0xffff, *t)).collect();
    let mut seen = HashSet::new();
    let mut encoded = HashSet::new();
    let mut repeated = 0;
    let mut undecoded = 0;
    for t in measured.iter_mut() {
        let Some(c) = t.counter else {
            undecoded += 1;
            continue;
        };
        if seen.insert(c) {
            t.src = draw.get(&c).copied();
        } else {
            repeated += 1;
        }
        if t.h4.is_some() {
            encoded.insert(c);
        }
    }
    // Counters drawn well inside the window: a margin for the pipeline at both ends.
    let margin = 100_000_000;
    let drawn: Vec<u32> = log
        .iter()
        .filter(|(_, t)| *t >= from + margin && *t + margin <= to)
        .map(|(c, _)| *c & 0xffff)
        .collect();
    SyntheticResult {
        pace: match options.pace {
            Pace::Composition => "a new counter every DWM composition".into(),
            Pace::EveryMs(ms) if options.text_content => {
                format!("a new counter and a third of a page scrolled every {ms} ms")
            }
            Pace::EveryMs(ms) => format!("a new counter and colour every {ms} ms"),
        },
        counters_drawn: drawn.len() as u64,
        counters_encoded: drawn.iter().filter(|c| encoded.contains(*c)).count() as u64,
        counters_skipped: drawn.iter().filter(|c| !seen.contains(*c)).count() as u64,
        repeated,
        undecoded,
    }
}

pub fn print(r: &BenchReport) {
    println!("OS build {}  adapter {}", r.os_build, r.adapter);
    if let Some(title) = &r.window {
        println!("window {title:?} on monitor {}", r.monitor);
    }
    println!(
        "{} mode: capture {}x{} -> encode {}x{} @ {} fps target, refresh {:?} Hz, {:.1} s measured after {} s warm-up",
        r.mode,
        r.capture_size[0],
        r.capture_size[1],
        r.encode_size[0],
        r.encode_size[1],
        r.fps_target,
        r.refresh_hz,
        r.seconds,
        r.warmup_seconds
    );
    println!(
        "permits {}  WGC buffers {}  MinUpdateInterval {}  timer {:?}  bitrate {}  min_inputs_before_output (probe) {:?}  inputs before first output {:?}  max in encoder {:?}",
        r.permit_target,
        r.pool_buffers,
        r.min_update_interval_set,
        r.timer,
        r.bitrate,
        r.min_inputs_before_output_probe,
        r.inputs_before_first_output,
        r.max_frames_in_encoder
    );
    if let Some(c) = &r.capture {
        println!("capture {}", c.describe());
    }
    let e = &r.encoder;
    println!(
        "encoder {} ({}), low latency confirmed {}, D3D11-aware {}",
        e.name,
        if e.hardware { "hardware" } else { "software" },
        e.low_latency_confirmed,
        e.d3d11_aware
    );
    println!(
        "fps captured {:.2}  submitted {:.2}  encoded {:.2}  {SINK_NOT_MEASURED}",
        r.fps_captured, r.fps_submitted, r.fps_encoded
    );
    println!("recorder {:?}", r.counts);
    println!("stream {:?}", r.stream);
    println!(
        "{:9} {:>6} {:>8} {:>8} {:>8} {:>8}   stage",
        "row", "n", "p50 ms", "p95 ms", "p99 ms", "max ms"
    );
    for (name, desc) in crate::trace::STAGES {
        if name.contains("H5") {
            println!("{name:9} {SINK_NOT_MEASURED}");
            continue;
        }
        if let Some(s) = r.stages.get(*name) {
            println!(
                "{:9} {:>6} {:>8.3} {:>8.3} {:>8.3} {:>8.3}   {}",
                name, s.n, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms, desc
            );
        }
    }
    println!("R1 (access unit -> sink): {SINK_NOT_MEASURED}");
    if let Some(s) = &r.synthetic {
        println!("synthetic: {s:?}");
    }
    println!(
        "rate control {}{}, frame budget {:.1} KB (bitrate / fps)",
        r.rate_control,
        r.peak_ratio
            .map(|k| format!(", peak {k} x mean"))
            .unwrap_or_default(),
        r.frame_budget_kb
    );
    if let Some([p50, p95, p99, max]) = r.frame_kb {
        println!(
            "frame size KB p50 {p50:.1}  p95 {p95:.1}  p99 {p99:.1}  max {max:.1}  (max {:.1}x budget)",
            max / r.frame_budget_kb.max(0.001)
        );
    }
    println!(
        "encoded {:.2} Mbit/s, {} keyframes",
        r.encoded_mbps, r.keyframes
    );
    if let Some(s) = &r.sps {
        println!(
            "SPS as written: profile {} level {} {}x{} zero-reorder {} VUI {:?}; normalised: {}",
            s.profile_idc,
            s.level_idc,
            s.width,
            s.height,
            s.declares_zero_reorder(),
            s.vui,
            r.vui_normalized
        );
    }
    for n in &r.notes {
        println!("note: {n}");
    }
    for e in r.errors.iter().take(20) {
        println!("error: {e}");
    }
}
