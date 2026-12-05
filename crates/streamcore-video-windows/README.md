# streamcore-video-windows

The Windows backend for `streamcore-video`: Windows.Graphics.Capture on the chosen adapter,
with DXGI Desktop Duplication and then GDI as the fallbacks for a display WGC cannot capture, an
`ID3D11VideoProcessor` for BGRA→NV12 scaling and conversion, and a Media Foundation
hardware H.264 encoder, with Microsoft's software H.264 encoder as the last fallback where no
hardware encoder works. It compiles only on Windows (`cfg(windows)`), behind two features that
are both off by default:

| Feature | Builds |
|---|---|
| `backends` | The backends a host streams with: `win::capture` (with `win::fallback`), `win::convert`, `win::encoder`, `win::queue`, `win::surfaces`, `win::probe` and the safe wrappers in `win::sys`. No binary, no command line. |
| `bench` | `backends`, and the measurement pieces: `win::bench`, `win::report`, `win::diag` and the `streamcore-video-windows-bench` binary driven by `scripts/run-video-windows-bench.sh`. |

A host depends on the crate with `features = ["backends"]`. Without either feature only the
portable modules build (statistics, the trace recorder, H.264 helpers, the adapter policy, the
software encoder's rules, the capture fallback's rules and the pointer drawing, the bench's
command-line parser and report model), which is what the tests on other platforms cover.

**The encoder's inputs before its first output.** `MfEncoderFactory::new` takes this figure, and
the stream's permit target follows from it (`win::encoder::plan_permits`). A host reads it with
`win::probe::inputs_before_first_output(luid, width, height, fps, bitrate)`: one short encoder
session with a stream's settings that ends at the first output. It starts Media Foundation for
its own duration and blocks while the encoder starts, so call it on a plain worker thread (not
the stream's executor, and not a thread in a single-threaded apartment) and before the stream's
encoder exists. `win::probe::run` is the bench's full probe, which also times the encoder.

## Backend rules

- **Threading.** Each stream's serial executor is a `DispatcherQueue` thread in a
  single-threaded apartment (STA), registered with MMCSS. Helper threads (the encoder event
  pump, bounded create and flush, encoder shutdown) run in the multithreaded apartment (MTA).
- **Nothing blocking on the executor at teardown.** Dropping an encoder hands
  `END_STREAMING`, `IMFShutdown` and `ShutdownObject` to an `mft-shutdown` thread, which joins
  the event thread and releases the MFT last; `MfEncoderFactory::wait_sessions` waits for them
  (the bench does, after close). Dropping the converter closes its fence thread's channel
  without joining it; `VpConverter::shutdown` joins, off the executor. An encoder whose
  creation fails after `ActivateObject` is shut down before the error returns (drivers limit
  encoder sessions per process).
- **Encoder failures end the session.** A failed MFT event, a failed `ProcessOutput`, a
  `GetEvent` that fails five times in a row (20 ms apart) or a lost device makes the event thread
  drop every frame in the encoder, the oldest with `DeviceLost` (the stream rebuilds the encoder)
  or `EncoderFailed { recoverable: false }`, fail later submits with the same error, and exit.
  Any other `ProcessInput` failure drops its frame and keeps its `NeedInput` credit. An
  invalidate whose flush overruns its bound drops the session's frames at once, so their
  permits do not hold admission. A keyframe request is applied when its input enters the MFT,
  never for a submit refused `Busy`.
- **Hardware encoders must be asynchronous, free-threaded MFTs.** Only hardware MFTs that set
  `MF_TRANSFORM_ASYNC` are used. Hardware encoder MFTs meet this by contract, which is why
  the encoder can be fed from the STA executor while its events are drained from an MTA
  helper thread. Opening a synchronous-only hardware MFT fails with "not an asynchronous MFT",
  and `bench probe` reports `async` for the encoder it used.
- **The software encoder is the last fallback.** The encoders are tried in this order
  (`win::sys::mf::create_h264`; `EncoderFactory::probe` lists them in the same order): the
  hardware H.264 MFTs Media Foundation lists for the stream's adapter; when it lists none, the
  adapter vendor's registered hardware MFTs, created directly; and last Microsoft's software
  H.264 encoder MFT, taken by its class id from what Media Foundation lists or created from it
  (no other synchronous H.264 MFT is used). A failed hardware create moves to the next hardware
  entry; the software encoder is used only for a stated reason, decided by
  `software::after_hardware` from the `HRESULT`s (`software::classify_hardware_error`):
  - no hardware MFT is listed or registered for the adapter (`HardwareSkip::NoneListed`), or
    every one answered "cannot" (`E_NOTIMPL`, `E_NOINTERFACE`, a class not registered, the
    media types refused, `MF_E_UNSUPPORTED_*` and the like: `NotAvailable`): software at once;
  - any other failure of a hardware MFT that exists (a driver error, a session limit while the
    previous session is still being released) is retried once, after the factory's closing
    sessions have been waited for (at most 750 ms), when the second round fits in the stream's
    bound on a create (3 s by default; a host that changes `create_bound_ns` must pass the same
    value to `MfEncoderFactory::set_create_bound`; 500 ms is kept for the software encoder). If it does not fit, or fails again, the software encoder is
    a stopgap (`Failed`), so the host still has a picture; that session ends itself after
    `software::hardware_retry_delay` (15 s, doubling to at most 240 s while it keeps
    happening) with a recoverable session failure, and the stream's rebuild tries hardware
    first again;
  - a lost device is `DeviceLost`, never the software encoder.

  The reason is typed: `EncoderSetup::hardware_skipped` (`Forced` for `--encoder software`),
  also `SessionStats::hardware_skipped`, with a note in the setup. So a computer with no usable
  hardware encoder (a virtual machine, a basic display driver, a GPU without an H.264 encoder)
  still gets a picture, and one whose encoder failed for a moment goes back to it. The adapter
  policy's `Software` choice names the display's own adapter: capture and convert run on its
  device and the encoder is fed from it. A hardware session that fails later is rebuilt on the
  same order, hardware first.
  - *One thread calls it.* The software encoder is a synchronous MFT and promises nothing
    about threads, so after its creation only the session's event thread calls it. `submit`,
    keyframe requests, `set_rate` and the invalidate's flush put a message on a channel; the
    event thread does the work and reports the output and then `NeedInput`, as an asynchronous
    MFT's events would. One frame is in the encoder at a time: a frame offered meanwhile is held
    (one deep) or refused `Busy`, never queued, so a slow CPU drops frames instead of falling
    behind. Dropping the encoder closes the channel; the event thread ends the stream after the
    frame it is encoding and the MFT is released once that thread is done.
  - *How a frame reaches it.* The encoder takes NV12 in system memory; the converted frame is
    an NV12 texture. Feeding the input (in `submit`, or at `NeedInput` for a held one; never
    for a submit refused `Busy`) records a copy of that texture into an NV12 staging texture on
    the same immediate context (so it runs after the convert that wrote the frame), signals a
    fence and flushes, without waiting. A frame of another size than the session's ends the
    session, so the stream rebuilds it. The event thread waits for that fence (not inside
    `Map`, which would hold the device lock the executor needs; the wait ends after 1 s
    whatever wakes it, and `Map` then reports a lost device), maps the staging texture and
    packs it into a 64-byte-aligned Media Foundation memory buffer, dropping the row padding
    (`software::pack_nv12`). Per frame that is one GPU copy and one CPU copy of 1.5 bytes per
    pixel (about 3 MB at 1920x1080) and one buffer allocation; up to four staging textures are
    kept. The time from `submit` to the output (the bench's H3 → H4) is readback and encode
    together.
  - *Settings* (each `ICodecAPI` value is read back; `probe` prints the table):
    `AVLowLatencyMode` on; `AVEncMPVDefaultBPictureCount` 0; `AVEncMPVGOPSize` 1 048 576 frames
    (no periodic keyframe in practice; keyframes come from `AVEncVideoForceKeyFrame` on
    request); `AVEncCommonQualityVsSpeed` 0 (fastest); `AVEncNumWorkerThreads` half the logical
    processors, at least 1 and at most 4, so the encoder cannot take the processors capture
    runs on; `AVEncCommonRealTime` on; H.264 Main, as for hardware. Rate control: streams ask
    for unconstrained VBR, which by its definition bounds only the mean, so on the CPU encoder
    they get peak-constrained VBR with the peak (`AVEncCommonMaxBitRate`) at twice the mean; any other
    `--rate-control` is kept as asked. `set_rate` changes `AVEncCommonMeanBitRate` between
    frames and moves `AVEncCommonMaxBitRate` with it at the same multiple, the peak first when
    the rate rises and the mean first when it falls, so the pair is valid after each step; both
    are read back into `SessionStats::rate`, and a value the encoder refuses is reported there
    and in the session's errors. The next change starts from the values the encoder took
    (`RateChange::mean_in_effect`, `peak_in_effect`): a refused peak on a rise holds the mean at
    the peak in effect, and a refused mean on a fall leaves the peak where it was. An input that gives no output (the encoder's low-latency mode
    is not in effect) is drained at once (`MFT_MESSAGE_COMMAND_DRAIN`, then `ProcessOutput`
    until it needs more input), so a still screen's last frame comes out.
  - *What a host is told.* `EncoderCaps::hardware` and `EncoderInfo::hardware` are false, and
    the caps advertise 1920x1080 at 30 fps (`software::MAX_WIDTH`, `MAX_HEIGHT`, `MAX_FPS`),
    the design's figure for this encoder: a host plans the stream within it. The encoder does
    not enforce it; a larger or faster session is created with a note and drops what the CPU
    cannot encode. `low_latency_rate_control` is `Requested` until a session has read
    low-latency mode back, then `Confirmed`. LTR, temporal layers and intra refresh are not
    used on either tier: `Unsupported`.
  - *Bench.* `--encoder software` makes `probe` and `bench` use the software encoder on any
    PC (`--encoder hardware` leaves it out; the default tries hardware first). The report then
    reads `encoder ... (software)`, with a note that frames are read back, and `hardware
    skipped: ...`. `probe --set-rate BPS` changes the rate once and prints the mean and peak as
    read back; `probe --drain` feeds frames back to back and drains them; `--low-latency off`
    creates sessions without low-latency mode; `--fail-hardware HRESULT[:N]` makes every
    hardware create fail with that code (in the first N rounds), to exercise the classification,
    the retry and the stopgap on a PC whose hardware encoder works. `report` prints each
    adapter's create order.
- **Desktop Duplication, then GDI, when WGC cannot capture a display.** A display is captured
  with WGC first. It moves to DXGI Desktop Duplication (`IDXGIOutputDuplication`), on a thread
  of its own (`win::fallback`), when WGC is not supported (`GraphicsCaptureSession::IsSupported`
  is false), when the display's capture item cannot be made, when the session fails to start, or
  when it starts and no frame arrives within 2 s (`capture_fallback::WGC_FIRST_FRAME_NS`; WGC
  delivers a display's picture as soon as it starts, so silence means it will deliver none: a
  virtual display adapter, some remote sessions). A lost device is `DeviceLost`, never another
  method; a display whose monitor is gone when the capture opens is `SourceGone`, and a start
  called on a thread without a `DispatcherQueue` is `Unsupported`. The rules are
  `capture_fallback`, pure functions with unit tests, as the software encoder's are `software`.
  - *WGC again.* Where WGC delivered no frame or failed to start for a reason that passes
    (`capture_fallback::retries_later`: not where it is not supported or not available), a
    one-shot timer on the executor tries it again after 15 s, then at doubling intervals up to
    4 min (`FIRST_RETRY_LATER`, `MAX_RETRY_LATER`), while Desktop Duplication (or GDI) keeps the
    picture coming: a display asleep when the stream started, or a GPU too busy to compose in time,
    gets WGC back (with rotation, any adapter, and the pointer drawn by the compositor). The
    new session is watched for its first frame as the first one was. Its first frame stops the
    thread (`Control::hand_over` waits out a frame the thread is delivering at that moment, so
    no frame of the thread follows WGC's) and is delivered; a layout is reported if WGC's size
    differs from the one the thread last reported. A session that delivers nothing again is
    stopped, and the thread goes on. Updates (`min_interval_ns`, `cursor`) reach both while
    both run, and a later session starts with them.
  - *What a host is told.* `WgcCapture::last_in_effect()` (and `in_effect()` per open capture)
    gives the method in use and each one passed over with why (`CaptureSkip`: `NotSupported`,
    `NotAvailable(HRESULT)`, `Failed(HRESULT)`, `NoFrames`, `OtherAdapter`, `Rotated`,
    `Forced`), and a note says the same. A host that wants to say so in its UI shows it when
    `CaptureInEffect::fell_back()`, and can call GDI "basic capture" when
    `CaptureInEffect::method.on_cpu()`. `caps()` is unchanged: the frames are BGRA textures on
    the stream's device, as WGC's are.
  - *Where it works.* Duplication reads the desktop image on the adapter that drives the
    output, so the display must be one of the stream device's adapter's outputs: a display
    driven by another adapter (a hybrid laptop's other GPU, the adapter policy's option A) is
    `OtherAdapter`. Its image comes as the panel scans it out, so a rotated display is
    `Rotated` rather than delivered on its side. It asks for BGRA (`DuplicateOutput1`, else
    `DuplicateOutput`); an image in any other format ends the method (`NotAvailable`). A
    display-only driver without duplication answers `DXGI_ERROR_UNSUPPORTED`. In each of these
    cases the capture moves to GDI. When no method is left (GDI failed too, or `--capture`
    allowed only one), `start` answers `Unsupported`, or, after WGC delivered nothing, the
    source is reported gone (`SourceGone::Unavailable`). While it runs, a frame of another size
    than the duplication's makes a new duplication, and a display turned to a rotated
    orientation moves to GDI; with Desktop Duplication alone (`--capture dxgi`) it keeps the
    last picture (a note says so) and is looked at again once a second until it is upright,
    rather than ending the stream.
  - *Frames.* `start` (and the first-frame watch) only starts the thread, which opens its
    method and answers the start's `op_done` itself (after the watch, it reports the source
    gone when no method opens), so a slow open never holds the executor; the stream's op
    timeout bounds an open that never returns. `stop` only signals the thread, which ends on its
    own (`wait_threads` waits for it, off the executor; the bench does after close).
    `AcquireNextFrame` waits at most 100 ms at a time (a stop is seen within that); a timeout
    is "no new frame". The first frame of each duplication is copied and delivered
    whatever it reports (it may report only the pointer on a still desktop), so a still desktop
    shows from the start and after a new duplication. Each new image is copied into a texture
    that keeps the latest desktop, then into a texture of the capture's own pool (at most 8),
    which goes back to the pool once its surface is released and every convert that read it
    has completed, as a WGC frame is closed (`surfaces::Hold::Pool`), or at once if it was not
    delivered. Frames are delivered from the capture thread, so
    the stream's convert and submit run there; the device is multithread-protected. The thread
    waits out the stream's minimum interval between frames (`CaptureSpec::min_interval_ns`,
    trimmed by half a refresh as for WGC's `MinUpdateInterval`, and changed by `update`); the
    changes in between are not lost, since duplication gathers them into its next frame.
    `source_present_ns` is the frame's `LastPresentTime`.
  - *The pointer* is drawn as WGC draws it: when `CaptureSpec::cursor` is `Composited` (and
    after `update` turns it on), never otherwise. Duplication delivers the desktop without the
    pointer and reports the pointer's position and shape on their own, so the part of the
    frame under the pointer is read back (a staging texture and a fence, waited on the capture
    thread), drawn into with the shape's rule (`pointer::draw`: monochrome AND/XOR masks,
    colour blended by alpha, masked colour replacing or XORing) and written again. A pointer
    that moves over an unchanged desktop makes a new frame only when it is shown.
  - *Lost access.* `DXGI_ERROR_ACCESS_LOST` (a desktop switch, a mode change, the secure
    desktop of a UAC prompt or the lock screen) makes a new duplication. While that fails for
    a reason that passes (access denied, not currently available), the stream keeps its last
    picture and the thread tries again after 50 ms, doubling to once a second. A new size is
    reported with `layout_changed`; an answer that it cannot capture moves the capture to GDI.
  - *GDI* (`sys::gdi`) is the basic capture that works on any display driver (a display-only
    driver, a virtual machine's basic display, a display on another adapter, a rotated one),
    at the CPU's cost. `BitBlt` (`SRCCOPY`) copies the display's rectangle from the screen into
    a top-down 32-bit DIB section, already upright and in physical pixels. It is called without
    `CAPTUREBLT`: under DWM (always on from Windows 8) the screen's device context reads the
    composed desktop, layered windows included, and the flag is known to make the pointer
    flicker, at every poll here. GDI has no event for a change, so the thread looks once every
    frame interval of the stream (about 30 times a second while the stream has none, not at the
    refresh rate: `gdi_poll_interval_ns`, `GDI_IDLE_POLL_NS`), makes the
    copy opaque (`BitBlt` leaves alpha undefined, and the video processor may blend by it) and
    delivers it only when it differs from the last one (`opaque_and_changed`), uploaded into a
    pool texture; `source_present_ns` is unknown. The pointer, when the capture shows it, is
    drawn into the copy by Windows (`GetCursorInfo`, `DrawIconEx`). A display that moves or
    changes size is copied from its new rectangle, with `layout_changed`; one whose monitor is
    gone (unplugged, or its handle no longer valid) ends the capture with `source_gone`
    (`SourceGone::Unavailable`), and the stream re-plans as for any source gone. A copy that
    fails for a reason that passes (the secure desktop) keeps the last picture and tries again
    after 50 ms, doubling to once a second. When GDI took over because Desktop Duplication failed at
    its start for a reason that passes (access denied, too many duplications of the output),
    GDI is a stopgap: the thread tries Desktop Duplication again after 15 s, doubling to every
    4 minutes (`retry_later_delay`), and goes back to it once it works, with a note and the
    in-effect report updated.
  - *A window has WGC only.* Desktop Duplication and GDI capture whole outputs. Where WGC is not
    supported, `open` of a `CaptureTarget::Window` answers `Unsupported`; a window session that
    fails to start answers as before. A host offers windows only where WGC works.
  - *Bench.* `bench --capture dxgi` captures with Desktop Duplication only, on any PC whose
    display is on the stream's adapter, and `--capture gdi` with GDI only (`--capture wgc`
    leaves both out; the default tries WGC first). `--fail-wgc HRESULT` makes every WGC session
    fail to start with that code, and `--fail-wgc frames` makes it start and deliver nothing;
    `:N` (`--fail-wgc frames:1`, `--fail-wgc 80004005:1`) fails only the first N sessions, so
    the later try at WGC takes the display back (after 15 s: run with the default 30 s or
    longer). `--fail-dxgi HRESULT[:N]` makes every duplication made (or the first N) fail with
    that code, so each fallback can be exercised where the methods before it work: a code that
    passes, such as `80070005:1`, shows GDI standing in and Desktop Duplication coming back.
    Unlike `--fail-wgc`, which a `WgcCapture` holds, `--fail-dxgi` is process-wide
    (`sys::dupl::fail_duplication`, a test hook a host never calls): every duplication of the
    run counts against N, of any capture or display. The report's `capture ...` line (and
    `capture` in the JSON) says which method the stream ended on and why the others were passed
    over; the notes say each move (`capture: ...`). With GDI, a synthetic run's capture rate is
    reported as it is, without the check that the display is awake.
- **Regions.** WGC captures the whole display (`region_in_surface: false`); the video
  processor crops `ConvertJob::source`, so a region needs the convert path and follows live
  moves without touching the capture.
- **A window as the source.** `CaptureTarget::Window { window_id }` captures one window with a
  capture item made for it (`IGraphicsCaptureItemInterop::CreateForWindow`); `caps()` lists
  `Window`, with `window_fit: false` because the backend never moves, resizes or raises the
  window (a host that fits the window to its client's screen does it with the input crate's
  `desktop::window_layout`, `restore_window` and `set_window_rect`; see *Fitting* below). `window_id` is a native window id: the window's handle value sign-extended to 64 bits
  (`window::handle_from_native_id`), which names the window on this computer until it closes and
  means nothing in another run. A host gets one from the input crate's
  `WindowId::native_id()`; the two crates share the number, not a dependency. `open` answers
  `InvalidSettings` for an id that is no handle or a window WGC will not capture, and
  `SourceGone` for a window that has closed. `enumerate()` lists displays only: which windows to
  offer is a rule about the desktop, and a host takes that list from the input crate's
  `desktop::running_apps`, capturing each entry's `content` window (the entry's own window,
  except for a legacy app whose taskbar window has no area and shows itself in a window it
  owns; such an app's content is read again with `desktop::resolve_content` after activating
  or restoring it).
  - *The picture* is the window as the compositor draws it, frame and client area (the
    rectangle `DWMWA_EXTENDED_FRAME_BOUNDS` reports), without whatever is in front of it. Menus,
    tooltips and dialogs are top-level windows of their own and are not in it.
  - *Size.* A window dragged by its edge has a new size on almost every frame, and every
    reported layout makes the consumer re-plan, so a window's new size is adopted only once it
    has held for 200 ms (`window::WINDOW_RESIZE_SETTLE_NS`): then the pool is recreated and
    `layout_changed` reports the window's size, the origin of its frame in desktop pixels, and
    the index and scale of the display most of it is on (a new layout epoch). One drag is one
    report. Meanwhile frames keep coming from the old buffers at their content size, clipped to
    the buffer: a window that shrank shows whole, one that grew shows the part that fits. A
    one-shot `DispatcherQueueTimer` on the executor thread adopts the size when no further
    frame arrives, so a resize made in one step (maximize, snap) waits 200 ms and no longer.
    A display's mode change is still adopted with the frame that reveals it. The rules are
    `window::SizeTracker`, tested on every platform. A move alone raises no frame and no event:
    a host that maps input polls the window's bounds (the input crate's
    `desktop::window_bounds`).
  - *Fitting* the window to a client's screen is the host's, with the input crate's
    `desktop` functions; the capture follows the new size as it follows any resize.
    `window_layout(id)` reads the window's outer rectangle (`GetWindowRect`), its visible frame
    (`DWMWA_EXTENDED_FRAME_BOUNDS`, the rectangle the capture shows), whether it is maximized,
    minimized or resizable (`WS_THICKFRAME`), and the work area and DPI of its monitor, all in
    physical pixels. `restore_window(id)` takes a maximized or minimized window back to its
    normal size (`SW_RESTORE`, sleeping on the caller up to 500 ms, so not on a UI or stream
    thread; at once false for a window Windows reports as hung). `WindowLayout::fit_to_aspect(w, h)` gives the outer rectangle that makes the
    visible frame the largest `w`:`h` rectangle in the work area, centred, with the invisible
    borders added back; `outer_is_near` tells a window that is already there, so a repeated fit
    leaves it alone; and `set_window_rect(id, rect)` asks for it (`SetWindowPos` with
    `SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS`, so a hung app cannot block the host;
    for a DPI-unaware or system-aware window that Windows stretches, in the window's own
    logical coordinates).
    They refuse the host's own windows, an elevated app's windows for a host that is not
    elevated, and a new size for a window without a sizing border.
  - *Closing* the window raises the item's `Closed`: `source_gone(SourceGone::Closed)`, once.
    A window that closed between `open` and `start` subscribing to `Closed` raised it to no one,
    so `start` asks again right after subscribing and reports it the same way, after the
    start's result (a start that fails on the dead item answers `SourceGone`).
  - *Minimized.* No WGC event says a window was minimized. Frames that arrive while it is
    (`IsIconic`, asked per frame) are dropped, whatever they hold, so the stream keeps its last
    picture, as it does on an idle screen, and frames resume when the window is restored. A
    host that wants to tell the user reads `minimized` from the window's bounds.
  - *Starting minimized.* The item may then have no size. The pool gets a 1 x 1 placeholder
    from which nothing is delivered: the first frame that carries a size only sizes the pool
    (at once, no settle time, with its `layout_changed`), and delivery starts with the next.
  - *Border and cursor.* As for a display: `IsBorderRequired = false` and
    `IsCursorCaptureEnabled` per `CaptureSpec::cursor`, each set only where this Windows has the
    property (the border switch came with Windows 11); otherwise a note says the border stays
    or the cursor is drawn. The cursor is drawn only while it is over the window.
  - *No region of a window.* `CaptureTarget::Region` names a display; a window is captured
    whole.
  - *Bench.* `bench --window TITLE` runs the stream on the front-most shown window whose title
    contains TITLE. Its notes give the window's frame bounds beside the capture item's size,
    every layout reported during the run, the window's place at the end, and how many frames
    were delivered while a size settled or dropped while the window was minimized. With
    `--size WxH` it also starts on a minimized window.
- **Capture frames outlive Rust's hold.** A WGC frame (or a capture thread's pool texture)
  read by a recorded blit stays open until the converter's fence passes that blit, even when the executor releases the surface
  as soon as `convert` returns (`Surfaces::retire` / `reap`). Only values the GPU has completed
  close frames: a fence wait that times out (a TDR in progress) leaves them open for a later
  value, or until the slot table is dropped. Frames the pool dropped unseen are reported with
  `CaptureEvents::skipped`.
- **Resizes.** The frame that reveals a new source size arrives in a buffer of the old size;
  it is reported at its content size (clipped to the buffer) and the converter reads only that
  part. The capture adopts the new size once `Recreate` succeeds, so a failed `Recreate` is
  retried with the next frame. A display's new size is adopted with the frame that reveals it; a
  window's once it has settled (see "A window as the source"). `stop` forgets the capture; a failed `start` unregisters and
  closes what it created.
- **Timer resolution (host rule).** Intel's Quick Sync H.264 MFT waits on the system timer.
  While a capture runs, the backend holds a reference-counted `TimerPeriod`: the first hold
  calls `timeBeginPeriod(1)` and opts the process out of timer-resolution power throttling
  (`PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION` set in the control mask and cleared in the
  state mask of `ProcessPowerThrottling`, read first with `GetProcessInformation`; no other
  bit changes, so EcoQoS or anything else the host set stays), so it also holds for a tray or
  service host with no visible window. The last release ends the period and puts the timer bits
  back as the first hold found them; nothing is held while idle, and `TimerPeriod::status`
  reports nothing applied then. If the current state cannot be read, the opt-out is skipped
  (`throttling_unreadable`) rather than overwrite the host's policy. A host that embeds the
  backend doesn't need to do anything; a host with its own encoder path should do the same.
  It costs power while streaming, which these measurements justify (an Intel integrated GPU;
  a remote-desktop session at 720p and 32 Hz on 11 Nov 2026, and the PC's own 3840x2160
  monitor at 59.94 Hz on 13 Nov 2026):

  | | encode p50 / p99 (probe, one in flight) | capture → encoded p50 / p99 (synthetic bench) |
  |---|---|---|
  | 720p remote desktop, default 15.6 ms tick | 14.3 / 16.1 ms | 15.5 / 23.8 ms |
  | 720p remote desktop, `TimerPeriod` held | 6.2 / 7.8 ms | 8.2 / 9.8 ms |
  | 720p remote desktop, `TimerPeriod` held, console minimized | 6.1 / 7.6 ms | |
  | 4K monitor, default 15.6 ms tick | 31.2 / 49.4 ms | 77.8 / 102.1 ms (only 28.8 of 58.9 fps encoded) |
  | 4K monitor, `TimerPeriod` held | 14.8 / 37.1 ms | 15.2 / 18.2 ms (58.9 fps) |

  The bench's `--timer-period off` measures without it.
- **Display geometry is in physical pixels.** A host process may be DPI unaware or system
  aware, and Windows then reports a scaled display in scaled units (a 3840x2160 monitor at 150 %
  reads as 2560x1440) while WGC delivers physical pixels. Adapter and output enumeration run
  under a per-monitor-aware thread context (`PhysicalPixels`) and read each monitor's rectangle
  with `GetMonitorInfoW`, so `DisplayLayout` sizes, origins and regions are physical whatever the
  host's manifest says; `scale` is the monitor's effective DPI / 96.
- **Refresh and rotation come from the display path.** `refresh_interval_ns(output)` reads the
  current mode's rate from `QueryDisplayConfig` as a fraction (59.94 Hz stays 60000/1001; the
  `EnumDisplaySettings` integer would say 59) for `StreamPlan::refresh_interval_ns`, and again for
  `StreamController::set_refresh_interval` after `WM_DISPLAYCHANGE`. `None` when unreadable. The
  same path gives `DisplayLayout::rotation` (Portrait reads 90, Portrait (flipped) 270). WGC frames
  arrive in desktop orientation in every rotation (checked on a 4K monitor in both portrait
  modes: 2160x3840, every barcode decoded), so the converter never rotates.
- **H0 is the frame's display time.** `SystemRelativeTime` is when the composition reaches the
  screen, and DWM hands the frame to WGC before that refresh: under constant redraw at 60 Hz it
  arrives about 12 ms early (H1 → H0 p50 11.7 ms), on an idle desktop at about the same time.
  `source_present_ns` carries it unchanged; stage offsets from H0 can be negative on Windows.
- **Stream changes.** On `MF_E_TRANSFORM_STREAM_CHANGE` the output type is adopted and
  `ProcessOutput` called once more, as MF's contract asks. Quick Sync answers that retry with
  E_UNEXPECTED and sends the pending frame with its next `METransformHaveOutput`: E_UNEXPECTED
  or "need more input" on the retry means "wait for the event", not an error.
- **Parameter sets.** SPS and PPS go into avcC from the keyframe, or from the output type's
  `MF_MT_MPEG_SEQUENCE_HEADER` when the keyframe does not carry them. The VUI normaliser rewrites
  the colour description and `bitstream_restriction` and keeps the encoder's `video_format`
  (5, unspecified, when it wrote none).
- **Unsafe code** is denied crate-wide and allowed only in `src/win/sys/`, where the
  D3D11, DXGI and Media Foundation calls live. Every `unsafe` block there carries a
  `SAFETY:` comment.
- **Hardware paths are measured on a real Windows PC**, from an interactive desktop session.
  Capture and adapter enumeration fail without a logged-on user. Hosted CI runs clippy only
  (`.github/workflows/windows-clippy.yml`).
