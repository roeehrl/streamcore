//! Media Foundation encoder MFTs: enumeration per adapter (`MFTEnum2` with the adapter LUID),
//! configuration for low latency with every `ICodecAPI` value read back, DXGI-surface input, and
//! the asynchronous event pump whose thread collects output as soon as the MFT reports it (R1).
//!
//! The software encoder (Microsoft's H.264 encoder MFT, the last fallback) is a synchronous MFT
//! that takes NV12 in system memory. It is driven through the same types: its pump thread is
//! the only thread that calls it, takes inputs, keyframe requests, bitrates and flushes from a
//! channel, reads each frame back from the GPU, encodes it, and reports `Output` and then
//! `NeedInput` as an asynchronous MFT's events would, one input at a time.

use super::com::now_ns;
use super::d3d::{FrameCopy, FrameReadbacks, Gpu, u64_to_luid};
use crate::model::{CodecSetting, EncoderInfo, EncoderSetup, RateChange};
use crate::software::{self, AfterHardware, EncoderChoice, HardwareFailure, HardwareSkip};
use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_FAIL, E_NOINTERFACE, E_UNEXPECTED, VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0_0, VT_BOOL, VT_UI4, VariantClear};
use windows::core::{Error, GUID, HRESULT, Interface, PWSTR, Result};

fn attr_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: valid attribute store; on success MF allocates the string, which is copied and
    // freed here.
    unsafe {
        attrs.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Whether an MFT call failed because the GPU device was removed, reset or hung (`DXGI_ERROR_*`,
/// or `D3DDDIERR_DEVICEREMOVED`, which some drivers' MFTs return as is): the session is gone and
/// the stream rebuilds the encoder (`MediaError::DeviceLost`). The codes are
/// `software::classify_hardware_error`'s, so a session and a create agree on them.
pub fn is_device_lost(code: HRESULT) -> bool {
    software::classify_hardware_error(code.0 as u32) == HardwareFailure::DeviceLost
}

// The portable tables in `software` against the names Windows gives the codes.
const _: () = {
    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, E_INVALIDARG, E_NOTIMPL, REGDB_E_CLASSNOTREG,
    };
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
        DXGI_ERROR_UNSUPPORTED,
    };
    let not_available = [
        E_NOTIMPL,
        E_NOINTERFACE,
        CLASS_E_CLASSNOTAVAILABLE,
        REGDB_E_CLASSNOTREG,
        DXGI_ERROR_UNSUPPORTED,
        MF_E_INVALIDMEDIATYPE,
        MF_E_NO_MORE_TYPES,
        MF_E_UNSUPPORTED_SERVICE,
        MF_E_INVALIDTYPE,
        MF_E_NOT_FOUND,
        MF_E_NOT_AVAILABLE,
        MF_E_ATTRIBUTENOTFOUND,
        MF_E_UNSUPPORTED_FORMAT,
        MF_E_TOPO_CODEC_NOT_FOUND,
        MF_E_TRANSFORM_TYPE_NOT_SET,
        MF_E_UNSUPPORTED_D3D_TYPE,
    ];
    let mut i = 0;
    while i < not_available.len() {
        assert!(software::is_not_available_code(not_available[i].0 as u32));
        i += 1;
    }
    let lost = [
        DXGI_ERROR_DEVICE_HUNG,
        DXGI_ERROR_DEVICE_REMOVED,
        DXGI_ERROR_DEVICE_RESET,
    ];
    let mut i = 0;
    while i < lost.len() {
        assert!(software::is_device_lost_code(lost[i].0 as u32));
        i += 1;
    }
    // A failure that may pass, and the session limit's usual answers, are not "cannot".
    assert!(!software::is_not_available_code(E_FAIL.0 as u32));
    assert!(!software::is_not_available_code(E_INVALIDARG.0 as u32));
    assert!(!software::is_not_available_code(
        MF_E_HW_MFT_FAILED_START_STREAMING.0 as u32
    ));
};

/// `ProcessInput` refused the input because the MFT is not accepting one (no `NeedInput`
/// credit, as the MFT sees it): the credit the caller took was not real.
pub fn is_not_accepting(e: &Error) -> bool {
    e.code() == MF_E_NOTACCEPTING
}

/// Releases an MFT's session: `IMFShutdown` for one created directly, `ShutdownObject` for an
/// activated one.
fn shut_down(activate: Option<&IMFActivate>, transform: &IMFTransform) {
    match activate {
        Some(activate) => {
            // SAFETY: valid activation object whose MFT was created; releases the MFT and its
            // hardware session.
            let _ = unsafe { activate.ShutdownObject() };
        }
        None => {
            if let Ok(s) = transform.cast::<IMFShutdown>() {
                // SAFETY: valid interface.
                let _ = unsafe { s.Shutdown() };
            }
        }
    }
}

/// Shuts a created MFT down when dropped, unless disarmed: every early return between creating
/// it and a configured encoder would otherwise leak the session, and hardware encoders limit
/// sessions per process.
struct ActivationGuard(Option<(Option<IMFActivate>, IMFTransform)>);

impl ActivationGuard {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for ActivationGuard {
    fn drop(&mut self) {
        if let Some((activate, transform)) = self.0.take() {
            shut_down(activate.as_ref(), &transform);
        }
    }
}

/// How a candidate's MFT is created.
enum Source {
    /// An activation object `MFTEnum2` returned.
    Activate(IMFActivate),
    /// A registered hardware encoder's CLSID, created with `CoCreateInstance` (`direct`).
    Direct(GUID),
}

/// An encoder MFT, not yet created.
pub struct Candidate {
    pub info: EncoderInfo,
    source: Source,
    /// The MFT's class id, where known.
    clsid: Option<GUID>,
}

/// The hardware H.264 encoders for the adapter `luid`: what `MFTEnum2` returns, or, when it
/// returns none, the registered hardware H.264 encoders of the adapter's vendor, created directly.
/// Some Windows installations enumerate no hardware MFT at all although the driver's MFTs are
/// registered and load (`encoders` diagnostics); the MFT then runs on the device it is given.
/// Enumeration also leaves out MFTs on purpose (field-of-use locked, blocked by the OS or the
/// driver, no hardware encode in this session): creating one directly overrides that, so a bad
/// stream from a `direct` encoder may be one Windows meant to exclude.
pub fn hardware_h264(luid: u64, vendor_id: u32) -> Result<Vec<Candidate>> {
    if !FORCE_DIRECT.load(Ordering::Relaxed) {
        let listed = enumerate_h264(true, Some(luid))?;
        if !listed.is_empty() {
            return Ok(listed);
        }
    }
    Ok(registered_hardware_h264(vendor_id))
}

/// `CLSID_CMSH264EncoderMFT`: Microsoft's software H.264 encoder MFT, part of Windows.
const CLSID_MS_H264_ENCODER: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

/// The software H.264 encoder: Microsoft's, and no other. It is taken from what Media
/// Foundation lists for NV12 input (by its class id; any other synchronous H.264 MFT a
/// computer has registered is never used) or, when it is not listed, created from that class id.
pub fn software_h264() -> Vec<Candidate> {
    let listed: Vec<Candidate> = enumerate_h264(false, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.clsid == Some(CLSID_MS_H264_ENCODER))
        .collect();
    if !listed.is_empty() {
        return listed;
    }
    vec![Candidate {
        clsid: Some(CLSID_MS_H264_ENCODER),
        info: EncoderInfo {
            name: "H264 Encoder MFT".into(),
            codec: "h264".into(),
            hardware: false,
            vendor_id: None,
            direct: true,
        },
        source: Source::Direct(CLSID_MS_H264_ENCODER),
    }]
}

/// The H.264 encoders for a stream on the adapter `luid`, in the order `create_h264` tries them
/// (`software::order`): the adapter's hardware encoders, then the software encoder. For a
/// listing (`EncoderFactory::probe`); a hardware enumeration that fails lists no hardware
/// encoder here, while `create_h264` decides from its error whether the software encoder may
/// be used.
pub fn h264_candidates(luid: u64, vendor_id: u32) -> Vec<Candidate> {
    let choice = encoder_choice();
    let hardware = if choice.tries_hardware() {
        hardware_h264(luid, vendor_id).unwrap_or_default()
    } else {
        Vec::new()
    };
    let software = if choice.tries_software() {
        software_h264()
    } else {
        Vec::new()
    };
    software::order(hardware, software, choice)
}

/// What `create_h264` did.
pub struct Created {
    /// The encoder, or the error to report when none was created.
    pub encoder: Result<Encoder>,
    /// Every attempt that failed on the way, in order.
    pub errors: Vec<String>,
    /// The device was lost while a hardware encoder was created: nothing else was tried.
    pub device_lost: bool,
}

/// Creates the H.264 encoder for a stream on `gpu`'s adapter: the first hardware encoder that
/// configures, else the software encoder, which is used only for a stated reason
/// (`EncoderSetup::hardware_skipped`, decided by `software::after_hardware`):
///
/// - no hardware encoder is listed or registered for the adapter, or every one of them
///   answered that it cannot do this stream: the software encoder, at once;
/// - a hardware encoder that exists failed to start (a driver error, a session limit while an
///   earlier session is still closing): `before_retry` runs, which should wait for sessions
///   that are closing for at most the time it is given, and the hardware encoders are tried
///   once more. Only if that fails too is the software encoder used, marked `Failed`, so the
///   stream has a picture meanwhile;
/// - the device was lost: an error, and no encoder.
///
/// `deadline` is when the caller stops waiting for the create (the stream's create bound). The
/// second round and the wait before it are fitted into the time left before it, keeping
/// `software::SOFTWARE_CREATE_RESERVE` for the software encoder (`software::hardware_retry_wait`):
/// when they do not fit, the software stopgap comes at once, so a slow failing driver still gets
/// a picture in time. The first round is tried in full, as before there was a retry.
pub fn create_h264(
    gpu: &Gpu,
    p: &Params,
    deadline: Instant,
    max_retry_wait: Duration,
    before_retry: &dyn Fn(Duration),
) -> Created {
    let choice = encoder_choice();
    let mut errors = Vec::new();
    let mut last: Option<Error> = None;
    let mut skip = HardwareSkip::Forced;
    if choice.tries_hardware() {
        let mut retried = false;
        loop {
            let round_start = Instant::now();
            let mut codes = Vec::new();
            let mut cut_short = false;
            let injected = injected_hardware_failure();
            match hardware_h264(gpu.luid, gpu.vendor_id()) {
                Ok(candidates) => {
                    for candidate in &candidates {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if retried && !software::time_for_another_candidate(left) {
                            errors.push(format!(
                                "{} not tried again: the time left is kept for the software \
                                 encoder",
                                candidate.info.name
                            ));
                            cut_short = true;
                            break;
                        }
                        let created = match injected {
                            Some(code) => Err(Error::new(
                                HRESULT(code as i32),
                                "failure injected for a test (--fail-hardware)",
                            )),
                            None => Encoder::create(candidate, gpu, p),
                        };
                        match created {
                            Ok(encoder) => {
                                return Created {
                                    encoder: Ok(encoder),
                                    errors,
                                    device_lost: false,
                                };
                            }
                            Err(e) => {
                                errors.push(format!("create {}: {e}", candidate.info.name));
                                codes.push(e.code().0 as u32);
                                last = Some(e);
                            }
                        }
                    }
                }
                Err(e) => {
                    errors.push(format!("enumerate hardware encoders: {e}"));
                    codes.push(e.code().0 as u32);
                    last = Some(e);
                }
            }
            let after = match software::after_hardware(&codes, retried) {
                // Candidates left untried say nothing about whether hardware can do the stream:
                // a stopgap, which tries hardware again later.
                AfterHardware::Software(_) if cut_short => {
                    AfterHardware::Software(HardwareSkip::Failed)
                }
                after => after,
            };
            match after {
                AfterHardware::Software(reason) => {
                    skip = reason;
                    break;
                }
                AfterHardware::RetryHardware => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let round = round_start.elapsed();
                    match software::hardware_retry_wait(left, round, max_retry_wait) {
                        Some(wait) => {
                            errors.push(
                                "a hardware encoder failed to start: trying once more".into(),
                            );
                            before_retry(wait);
                            retried = true;
                        }
                        None => {
                            errors.push(format!(
                                "a hardware encoder failed to start; no time to try again \
                                 (that round took {} ms, {} ms left of the create)",
                                round.as_millis(),
                                left.as_millis()
                            ));
                            skip = HardwareSkip::Failed;
                            break;
                        }
                    }
                }
                AfterHardware::DeviceLost => {
                    return Created {
                        encoder: Err(last.unwrap_or_else(|| Error::from(E_FAIL))),
                        errors,
                        device_lost: true,
                    };
                }
            }
        }
    }
    if choice.tries_software() {
        for candidate in &software_h264() {
            match Encoder::create(candidate, gpu, p) {
                Ok(mut encoder) => {
                    encoder.setup.hardware_skipped = Some(skip);
                    encoder
                        .setup
                        .notes
                        .push(format!("no hardware encoder: {}", skip.reason()));
                    return Created {
                        encoder: Ok(encoder),
                        errors,
                        device_lost: false,
                    };
                }
                Err(e) => {
                    errors.push(format!("create {}: {e}", candidate.info.name));
                    last = Some(e);
                }
            }
        }
    }
    Created {
        encoder: Err(last.unwrap_or_else(|| Error::new(E_FAIL, "no H.264 encoder MFT"))),
        errors,
        device_lost: false,
    }
}

static ENCODER_CHOICE: AtomicU8 = AtomicU8::new(0);

/// Test hook (the bench's `--encoder`): `h264_candidates` leaves out the hardware encoders or
/// the software encoder, so either tier can be measured on a computer that has both.
pub fn force_encoder(choice: EncoderChoice) {
    let value = match choice {
        EncoderChoice::Auto => 0,
        EncoderChoice::Hardware => 1,
        EncoderChoice::Software => 2,
    };
    ENCODER_CHOICE.store(value, Ordering::Relaxed);
}

fn encoder_choice() -> EncoderChoice {
    match ENCODER_CHOICE.load(Ordering::Relaxed) {
        1 => EncoderChoice::Hardware,
        2 => EncoderChoice::Software,
        _ => EncoderChoice::Auto,
    }
}

/// `--fail-hardware`: the `HRESULT` every hardware create of a round fails with (0: none), and
/// how many more rounds fail (`u32::MAX`: every one).
static FAIL_HARDWARE_CODE: AtomicU32 = AtomicU32::new(0);
static FAIL_HARDWARE_ROUNDS: AtomicU32 = AtomicU32::new(0);

/// Test hook (the bench's `--fail-hardware`): in the next `rounds` rounds of `create_h264`
/// (`None`: all of them), every hardware encoder fails to create with `code` instead of being
/// created, so the classification, the retry and the software stopgap can be exercised on a
/// computer whose hardware encoder works. A first create that retries uses two rounds.
pub fn fail_hardware(code: u32, rounds: Option<u32>) {
    FAIL_HARDWARE_ROUNDS.store(rounds.unwrap_or(u32::MAX), Ordering::Relaxed);
    FAIL_HARDWARE_CODE.store(code, Ordering::Relaxed);
}

/// The failure injected into this round, if any (one round used up).
fn injected_hardware_failure() -> Option<u32> {
    let code = FAIL_HARDWARE_CODE.load(Ordering::Relaxed);
    if code == 0 {
        return None;
    }
    FAIL_HARDWARE_ROUNDS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
            0 => None,
            u32::MAX => Some(u32::MAX),
            n => Some(n - 1),
        })
        .ok()
        .map(|_| code)
}

static NO_LOW_LATENCY: AtomicBool = AtomicBool::new(false);

/// Test hook (the bench's `--low-latency off`): sessions are created without asking for
/// low-latency mode (neither `MF_LOW_LATENCY` nor `AVLowLatencyMode`), so an encoder that holds
/// frames back, and the software encoder's drain for it, can be exercised.
pub fn ask_low_latency(on: bool) {
    NO_LOW_LATENCY.store(!on, Ordering::Relaxed);
}

fn ask_low_latency_now() -> bool {
    !NO_LOW_LATENCY.load(Ordering::Relaxed)
}

static FORCE_DIRECT: AtomicBool = AtomicBool::new(false);

/// Test hook (the bench's `--direct-mft`): `hardware_h264` skips enumeration and always creates
/// the registered encoder directly, so the fallback can be exercised where enumeration works.
pub fn force_direct(on: bool) {
    FORCE_DIRECT.store(on, Ordering::Relaxed);
}

/// The PCI vendor a hardware MFT belongs to: its `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`
/// (`VEN_10DE`), else the vendor its name starts with. `None`: unknown (not used).
fn mft_vendor(name: &str, attrs: Option<&IMFAttributes>) -> Option<u32> {
    if let Some(v) = attrs.and_then(|a| attr_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)) {
        let hex = v.trim_start_matches("VEN_").trim_start_matches("ven_");
        if let Ok(id) = u32::from_str_radix(hex, 16) {
            return Some(id);
        }
    }
    let name = name.to_ascii_lowercase();
    [
        ("nvidia", 0x10de),
        ("amd", 0x1002),
        ("intel", 0x8086),
        ("qualcomm", 0x5143),
    ]
    .iter()
    .find(|(brand, _)| name.starts_with(brand))
    .map(|&(_, id)| id)
}

/// Whether `types` (as `MFTGetInfo` returned them) lists `subtype`; an MFT that registered no
/// types is not ruled out.
fn lists(types: *mut MFT_REGISTER_TYPE_INFO, count: u32, subtype: &GUID) -> bool {
    if types.is_null() || count == 0 {
        return true;
    }
    // SAFETY: MFTGetInfo returned `count` entries in this array.
    unsafe { std::slice::from_raw_parts(types, count as usize) }
        .iter()
        .any(|t| t.guidSubtype == *subtype)
}

/// The registered hardware video encoders (`MFTFlags` with `MFT_ENUM_FLAG_HARDWARE`) that take
/// NV12 and give H.264, of `vendor_id`.
fn registered_hardware_h264(vendor_id: u32) -> Vec<Candidate> {
    use super::reg::{ENCODER_CATEGORY, Key, parse_guid};
    use windows::Win32::System::Registry::HKEY_CLASSES_ROOT;
    let Some(category) = Key::open(HKEY_CLASSES_ROOT, ENCODER_CATEGORY) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut typed_flags = Vec::new();
    for clsid in category.subkeys() {
        let Some(guid) = parse_guid(&clsid) else {
            continue;
        };
        let flags = Key::open(
            HKEY_CLASSES_ROOT,
            &format!(r"MediaFoundation\Transforms\{clsid}"),
        )
        .and_then(|k| k.dword("MFTFlags"))
        .unwrap_or(0);
        if flags & MFT_ENUM_FLAG_HARDWARE.0 as u32 == 0 {
            continue;
        }
        let mut name = PWSTR::null();
        let (mut ins, mut in_count) = (std::ptr::null_mut(), 0u32);
        let (mut outs, mut out_count) = (std::ptr::null_mut(), 0u32);
        let mut attrs: Option<IMFAttributes> = None;
        // SAFETY: every out pointer is a valid local; MF allocates the name and type arrays,
        // freed below.
        let got = unsafe {
            MFTGetInfo(
                guid,
                Some(&mut name),
                Some(&mut ins),
                Some(&mut in_count),
                Some(&mut outs),
                Some(&mut out_count),
                Some(&mut attrs),
            )
        };
        // SAFETY: on success the name is MF-allocated (or null); copied, then freed.
        let friendly = unsafe {
            let s = name.to_string().unwrap_or_default();
            if !name.is_null() {
                CoTaskMemFree(Some(name.0 as *const _));
            }
            s
        };
        // Registered NV12 and H.264 types explicitly: tried before an MFT that registered none.
        let typed = !ins.is_null() && in_count > 0 && !outs.is_null() && out_count > 0;
        let fits = got.is_ok()
            && lists(ins, in_count, &MFVideoFormat_NV12)
            && lists(outs, out_count, &MFVideoFormat_H264);
        // SAFETY: the arrays MF allocated (null when none).
        unsafe {
            CoTaskMemFree(Some(ins as *const _));
            CoTaskMemFree(Some(outs as *const _));
        }
        let vendor = mft_vendor(&friendly, attrs.as_ref());
        if !fits || vendor != Some(vendor_id) {
            continue;
        }
        out.push(Candidate {
            info: EncoderInfo {
                name: friendly,
                codec: "h264".into(),
                hardware: true,
                vendor_id: Some(format!("VEN_{vendor_id:04X}")),
                direct: true,
            },
            source: Source::Direct(guid),
            clsid: Some(guid),
        });
        typed_flags.push(typed);
    }
    let mut order: Vec<(bool, Candidate)> = typed_flags.into_iter().zip(out).collect();
    order.sort_by_key(|(typed, _)| !*typed);
    order.into_iter().map(|(_, c)| c).collect()
}

/// H.264 encoder MFTs for NV12 input: the hardware ones scoped to the adapter `luid`, or the
/// synchronous software ones.
pub fn enumerate_h264(hardware: bool, luid: Option<u64>) -> Result<Vec<Candidate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = if hardware {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    };
    let mut attrs: Option<IMFAttributes> = None;
    if let Some(l) = luid {
        let luid = u64_to_luid(l);
        // SAFETY: creates an attribute store; the out pointer is a valid local.
        unsafe { MFCreateAttributes(&mut attrs, 1)? };
        let a = attrs.as_ref().ok_or_else(Error::empty)?;
        // SAFETY: LUID is a plain 8-byte struct; the bytes are read for the call only.
        let bytes = unsafe {
            std::slice::from_raw_parts((&raw const luid).cast::<u8>(), std::mem::size_of_val(&luid))
        };
        // SAFETY: valid attribute store; SetBlob copies the bytes.
        unsafe { a.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)? };
    }
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the type-info structs and out pointers are valid locals; MF allocates the array.
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            attrs.as_ref(),
            &mut array,
            &mut count,
        )?;
    }
    let mut out = Vec::new();
    if array.is_null() {
        return Ok(out);
    }
    // SAFETY: MFTEnum2 returned `count` activation pointers in a CoTaskMemAlloc'd array; each
    // element's reference is taken (leaving None behind) and the array is freed once.
    unsafe {
        for slot in std::slice::from_raw_parts_mut(array, count as usize) {
            if let Some(activate) = slot.take() {
                let info = match activate.cast::<IMFAttributes>() {
                    Ok(attrs) => EncoderInfo {
                        name: attr_string(&attrs, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default(),
                        codec: "h264".into(),
                        hardware,
                        vendor_id: attr_string(&attrs, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
                        direct: false,
                    },
                    Err(_) => EncoderInfo::default(),
                };
                let clsid = activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok();
                out.push(Candidate {
                    info,
                    source: Source::Activate(activate),
                    clsid,
                });
            }
        }
        CoTaskMemFree(Some(array as *const _));
    }
    Ok(out)
}

/// `eAVEncCommonRateControlMode_UnconstrainedVBR`, the rate control streams use: a repeat of a
/// still image comes out at a few KB, where CBR pads it to the full per-frame budget (6.3.1).
pub const RATE_CONTROL_VBR: u32 = eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32;

/// Encoder parameters.
#[derive(Clone, Debug)]
pub struct Params {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// `AVEncCommonRateControlMode` (`eAVEncCommonRateControlMode`).
    pub rate_control: u32,
    /// `AVEncCommonMaxBitRate`, set only when given (peak-constrained VBR).
    pub max_bitrate: Option<u32>,
}

impl Params {
    /// These parameters as the software encoder takes them (`software::rate_control`).
    fn for_software(&self) -> Self {
        let (rate_control, max_bitrate) =
            software::rate_control(self.rate_control, self.bitrate, self.max_bitrate);
        Self {
            rate_control,
            max_bitrate,
            ..self.clone()
        }
    }
}

#[derive(Clone, Copy)]
enum Val {
    U32(u32),
    Bool(bool),
}

impl Val {
    fn text(self) -> String {
        match self {
            Val::U32(v) => v.to_string(),
            Val::Bool(b) => b.to_string(),
        }
    }
}

fn variant(v: Val) -> VARIANT {
    let mut var = VARIANT::default();
    let mut inner = VARIANT_0_0::default();
    match v {
        Val::U32(x) => {
            inner.vt = VT_UI4;
            inner.Anonymous.ulVal = x;
        }
        Val::Bool(b) => {
            inner.vt = VT_BOOL;
            inner.Anonymous.boolVal = if b { VARIANT_TRUE } else { VARIANT_BOOL(0) };
        }
    }
    var.Anonymous.Anonymous = ManuallyDrop::new(inner);
    var
}

fn read_variant(var: &VARIANT) -> Option<String> {
    // SAFETY: reads the tag, then only the union member the tag names.
    unsafe {
        let inner = &var.Anonymous.Anonymous;
        match inner.vt {
            VT_UI4 => Some(inner.Anonymous.ulVal.to_string()),
            VT_BOOL => Some((inner.Anonymous.boolVal.0 != 0).to_string()),
            other => Some(format!("vt={}", other.0)),
        }
    }
}

/// One encoder input: a sample wrapping an NV12 texture or, for the software encoder, the
/// texture's copy on its way to system memory.
pub struct Sample(SampleKind);

enum SampleKind {
    Surface(IMFSample),
    /// Taken, once, by `process_input`.
    Readback(Mutex<Option<PendingFrame>>),
}

// SAFETY: samples and DXGI surface buffers from MFCreateSample/MFCreateDXGISurfaceBuffer are
// free-threaded Media Foundation objects; a held input is created on the executor and handed,
// once, to the event thread that feeds it. A readback input holds Direct3D objects only.
unsafe impl Send for Sample {}

/// A converted frame offered to a synchronous MFT, not yet copied: the book may still refuse it.
struct PendingFrame {
    texture: ID3D11Texture2D,
    time_100ns: i64,
    duration_100ns: i64,
}

/// A frame for a synchronous MFT, queued for its pump thread.
struct SyncInput {
    copy: FrameCopy,
    time_100ns: i64,
    duration_100ns: i64,
    /// `SyncSide::flushes` when the frame was copied: a flush since then discards it.
    flushes: u64,
}

/// What the other threads ask of a synchronous MFT's pump thread, in order.
enum Cmd {
    Input(SyncInput),
    /// An IDR on the next input.
    ForceKeyframe,
    Bitrate(u32),
    /// Discard what is pending, then answer.
    Flush(mpsc::Sender<()>),
    /// Bring out every frame the MFT holds back.
    Drain,
}

/// How long `flush` waits for a synchronous MFT's pump thread (the caller bounds it further).
const SYNC_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// How many times in a row a synchronous MFT's pump asks for output again after an output type
/// change gave nothing definite (`Pulled::Pending`), before it takes the MFT as having nothing
/// more (and says so once in a note).
const SYNC_PENDING_PULLS: u32 = 4;

/// The callers' side of a synchronous MFT: the channel to its pump thread and the readback.
struct SyncSide {
    /// `None` once `shutdown` has closed the channel, which ends the pump.
    tx: Mutex<Option<mpsc::Sender<Cmd>>>,
    /// Taken by `event_pump`.
    rx: Mutex<Option<mpsc::Receiver<Cmd>>>,
    readbacks: Arc<FrameReadbacks>,
    flushes: Arc<AtomicU64>,
}

impl SyncSide {
    fn send(&self, cmd: Cmd) -> Result<()> {
        let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        tx.as_ref()
            .and_then(|tx| tx.send(cmd).ok())
            .ok_or_else(|| Error::new(E_FAIL, "the encoder is shut down"))
    }
}

/// An activated, configured, streaming encoder MFT: an asynchronous hardware one, or the
/// synchronous software one behind its pump thread.
pub struct Encoder {
    /// `None` for an MFT created directly.
    activate: Option<IMFActivate>,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    /// `None` for a synchronous MFT.
    events: Option<IMFMediaEventGenerator>,
    input_id: u32,
    output_id: u32,
    provides_samples: bool,
    output_buffer_size: u32,
    pub setup: EncoderSetup,
    /// Set by `shutdown`: a `HaveOutput` the pump reads afterwards is teardown, not an error.
    closing: Arc<AtomicBool>,
    /// `Some` for a synchronous MFT.
    sync: Option<SyncSide>,
    /// The mean and peak bitrate in effect (an asynchronous MFT's; a synchronous one's pump
    /// keeps its own from these): what the encoder took, not what was last asked for.
    rate: Mutex<software::RateInEffect>,
    /// The session's first mean and peak bitrate, when it has a peak
    /// (`AVEncCommonMaxBitRate`): the peak keeps that multiple of the mean (`set_bitrate`).
    peak: Option<(u32, u32)>,
    /// An asynchronous MFT's last bitrate change, as read back.
    last_rate: Mutex<Option<RateChange>>,
    /// A stopgap software session ends itself this long after its pump starts
    /// (`retry_hardware_after`).
    hardware_retry: Option<Duration>,
    // Kept alive for the encoder's lifetime (an asynchronous MFT's device manager).
    _manager: Option<IMFDXGIDeviceManager>,
}

// SAFETY: hardware encoder MFTs are asynchronous MFTs, which are free-threaded by contract: the
// client calls ProcessInput and ProcessOutput from different threads in response to events
// (MF "Asynchronous MFTs"). The executor calls ProcessInput, ProcessMessage and ICodecAPI; the
// event thread calls GetEvent, ProcessInput (a held input) and ProcessOutput. ProcessInput calls
// are serialised by the caller.
// A synchronous MFT makes no such promise, so once it is created only one thread calls it: the
// pump thread (ProcessInput, ProcessOutput, ProcessMessage, ICodecAPI, the output type), which
// the other threads reach through a channel. `Drop` releases it after that thread has ended.
unsafe impl Send for Encoder {}
// SAFETY: as above; every method takes `&self`, and calls the MFT only if it is asynchronous.
unsafe impl Sync for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // A synchronous MFT is not shut down by `shutdown` (another thread may be inside it):
        // it is released here, when its pump thread has ended and nothing else refers to it.
        if self.sync.is_some() {
            shut_down(self.activate.as_ref(), &self.transform);
        }
    }
}

impl Encoder {
    /// Activates `candidate` on `gpu`'s device and configures it for low-latency H.264 Main, no
    /// B frames, an IDR only on request. A hardware candidate must be an asynchronous MFT and
    /// gets the device; a software candidate must be a synchronous one and gets frames read
    /// back from the device, with its rate control, speed and thread count set for interactive
    /// use (`software`).
    pub fn create(candidate: &Candidate, gpu: &Gpu, p: &Params) -> Result<Self> {
        let software = !candidate.info.hardware;
        let software_params;
        let p = if software {
            software_params = p.for_software();
            &software_params
        } else {
            p
        };
        let mut setup = EncoderSetup {
            name: candidate.info.name.clone(),
            hardware: candidate.info.hardware,
            width: p.width,
            height: p.height,
            fps: p.fps,
            bitrate: u64::from(p.bitrate),
            ..EncoderSetup::default()
        };
        let (activate, transform): (Option<IMFActivate>, IMFTransform) = match &candidate.source {
            // SAFETY: valid activation object; creates the MFT.
            Source::Activate(a) => (Some(a.clone()), unsafe { a.ActivateObject()? }),
            // SAFETY: a registered hardware encoder's CLSID; the MFT gets this stream's device
            // through MFT_MESSAGE_SET_D3D_MANAGER below, like an activated one.
            Source::Direct(clsid) => (None, unsafe {
                CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER)?
            }),
        };
        if software {
            setup.notes.push(
                "software encoder: every frame is read back from the GPU and encoded on the CPU"
                    .into(),
            );
            if software::above_ceiling(p.width, p.height, p.fps) {
                setup.notes.push(format!(
                    "above the software encoder's advertised ceiling ({}x{} at {} fps): expect \
                     dropped frames",
                    software::MAX_WIDTH,
                    software::MAX_HEIGHT,
                    software::MAX_FPS
                ));
            }
            if candidate.info.direct {
                setup
                    .notes
                    .push("created from its class id: Media Foundation did not list it".into());
            }
        } else if candidate.info.direct {
            setup.notes.push(
                "created from its registration: Media Foundation listed no hardware encoder \
                 (this can override an exclusion Windows or the driver meant)"
                    .into(),
            );
        }
        let guard = ActivationGuard(Some((activate.clone(), transform.clone())));
        // SAFETY: valid MFT; attribute calls take valid GUID pointers.
        let attrs = match unsafe { transform.GetAttributes() } {
            Ok(attrs) => Some(attrs),
            // A synchronous MFT need not have an attribute store.
            Err(_) if software => None,
            Err(e) => return Err(e),
        };
        setup.asynchronous = attrs.as_ref().is_some_and(|attrs| {
            // SAFETY: as above.
            unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) == 1
        });
        let events: Option<IMFMediaEventGenerator> = match (software, setup.asynchronous) {
            (false, true) => Some(
                transform
                    .cast()
                    .map_err(|_| Error::new(E_NOINTERFACE, "not an asynchronous MFT"))?,
            ),
            // `E_NOINTERFACE`, like `MF_E_INVALIDMEDIATYPE` below: this encoder cannot be used,
            // which is not a failure that passes (`software::classify_hardware_error`).
            (false, false) => return Err(Error::new(E_NOINTERFACE, "not an asynchronous MFT")),
            (true, false) => None,
            (true, true) => {
                return Err(Error::new(
                    E_FAIL,
                    "an asynchronous MFT listed as a software encoder",
                ));
            }
        };
        if let Some(attrs) = &attrs {
            if events.is_some() {
                // SAFETY: as above; unlocking is required before using an async MFT.
                unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)? };
            }
            if ask_low_latency_now() {
                // SAFETY: as above.
                if let Err(e) = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) } {
                    setup.notes.push(format!("MF_LOW_LATENCY attribute: {e}"));
                }
            }
            // SAFETY: as above.
            setup.d3d11_aware = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) == 1;
        }

        let (mut input_id, mut output_id) = (0u32, 0u32);
        let mut ins = [0u32; 1];
        let mut outs = [0u32; 1];
        // SAFETY: valid MFT; slices sized for one stream each. E_NOTIMPL means IDs 0 and 0.
        if unsafe { transform.GetStreamIDs(&mut ins, &mut outs) }.is_ok() {
            input_id = ins[0];
            output_id = outs[0];
        }

        // The software encoder works in system memory: it gets no device, and its frames are
        // read back for it (`sample`).
        let manager = if software {
            None
        } else {
            let mut manager = None;
            let mut token = 0u32;
            // SAFETY: out pointers are valid locals.
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
            let manager: IMFDXGIDeviceManager = manager.ok_or_else(Error::empty)?;
            // SAFETY: valid manager and device; the token came from MFCreateDXGIDeviceManager.
            unsafe { manager.ResetDevice(&gpu.device, token)? };
            // SAFETY: the MFT AddRefs the manager it is given; this struct keeps its own
            // reference.
            unsafe {
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?
            };
            Some(manager)
        };

        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        let mut wanted: Vec<(&str, GUID, Val)> = vec![
            (
                "AVLowLatencyMode",
                CODECAPI_AVLowLatencyMode,
                Val::Bool(true),
            ),
            (
                "AVEncCommonRateControlMode",
                CODECAPI_AVEncCommonRateControlMode,
                Val::U32(p.rate_control),
            ),
            (
                "AVEncCommonMeanBitRate",
                CODECAPI_AVEncCommonMeanBitRate,
                Val::U32(p.bitrate),
            ),
            (
                "AVEncMPVDefaultBPictureCount",
                CODECAPI_AVEncMPVDefaultBPictureCount,
                Val::U32(0),
            ),
            // No periodic IDR; the stream asks for one when it needs it. 0 says so to hardware
            // encoders; the software encoder gets a GOP too long to end (`software::GOP_FRAMES`).
            (
                "AVEncMPVGOPSize",
                CODECAPI_AVEncMPVGOPSize,
                Val::U32(if software { software::GOP_FRAMES } else { 0 }),
            ),
        ];
        if software {
            let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
            wanted.extend([
                // Speed over quality: the encoder shares the CPU with everything else.
                (
                    "AVEncCommonQualityVsSpeed",
                    CODECAPI_AVEncCommonQualityVsSpeed,
                    Val::U32(software::QUALITY_VS_SPEED),
                ),
                // Bounded, so the encoder cannot starve capture.
                (
                    "AVEncNumWorkerThreads",
                    CODECAPI_AVEncNumWorkerThreads,
                    Val::U32(software::worker_threads(cpus)),
                ),
                (
                    "AVEncCommonRealTime",
                    CODECAPI_AVEncCommonRealTime,
                    Val::Bool(true),
                ),
            ]);
        }
        if !ask_low_latency_now() {
            wanted.retain(|(name, _, _)| *name != "AVLowLatencyMode");
            setup
                .notes
                .push("low-latency mode not asked for (--low-latency off)".into());
        }
        if let Some(max) = p.max_bitrate {
            wanted.push((
                "AVEncCommonMaxBitRate",
                CODECAPI_AVEncCommonMaxBitRate,
                Val::U32(max),
            ));
        }
        match &codec_api {
            Some(api) => {
                for (name, key, val) in &wanted {
                    let mut status = "confirmed";
                    // SAFETY: valid ICodecAPI; GUID pointer valid for the call.
                    if unsafe { api.IsSupported(key) }.is_err() {
                        status = "unsupported";
                    } else {
                        let v = variant(*val);
                        // SAFETY: as above; VT_UI4/VT_BOOL variants own no memory.
                        if let Err(e) = unsafe { api.SetValue(key, &v) } {
                            status = "rejected";
                            setup.notes.push(format!("SetValue {name}: {e}"));
                        }
                    }
                    setup.settings.push(CodecSetting {
                        name: (*name).to_string(),
                        requested: val.text(),
                        status: status.into(),
                        readback: None,
                    });
                }
            }
            None => setup.notes.push("no ICodecAPI".into()),
        }

        // Output type first, then input type (the H.264 encoder MFT's rule).
        // SAFETY: creates a media type; every Set* takes valid GUID pointers and plain values.
        let out_type = unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            t.SetUINT32(&MF_MT_AVG_BITRATE, p.bitrate)?;
            t.SetUINT64(
                &MF_MT_FRAME_SIZE,
                (u64::from(p.width) << 32) | u64::from(p.height),
            )?;
            t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(p.fps) << 32) | 1)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            t
        };
        // SAFETY: valid MFT and media type.
        unsafe { transform.SetOutputType(output_id, &out_type, 0)? };

        let mut input_set = false;
        for i in 0..32 {
            // SAFETY: valid MFT; MF_E_NO_MORE_TYPES ends the list.
            let Ok(t) = (unsafe { transform.GetInputAvailableType(input_id, i) }) else {
                break;
            };
            // SAFETY: valid media type.
            if unsafe { t.GetGUID(&MF_MT_SUBTYPE) }.ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            // SAFETY: valid media type and MFT; plain values.
            unsafe {
                t.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(p.width) << 32) | u64::from(p.height),
                )?;
                t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(p.fps) << 32) | 1)?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                transform.SetInputType(input_id, &t, 0)?;
            }
            input_set = true;
            break;
        }
        if !input_set {
            return Err(Error::new(
                MF_E_INVALIDMEDIATYPE,
                "encoder offers no NV12 input type",
            ));
        }

        if let Some(api) = &codec_api {
            for (s, (_, key, val)) in setup.settings.iter_mut().zip(&wanted) {
                if s.status != "confirmed" {
                    continue;
                }
                // SAFETY: valid ICodecAPI; the returned VARIANT is cleared after reading.
                match unsafe { api.GetValue(key) } {
                    Ok(mut v) => {
                        s.readback = read_variant(&v);
                        // SAFETY: a VARIANT returned to us; clearing frees nothing for integer
                        // types and is required for any other.
                        let _ = unsafe { VariantClear(&mut v) };
                        if s.readback.as_deref() != Some(val.text().as_str()) {
                            s.status = "differs".into();
                        }
                    }
                    Err(_) => s.status = "unreadable".into(),
                }
            }
        }
        setup.low_latency_confirmed = setup
            .settings
            .iter()
            .any(|s| s.name == "AVLowLatencyMode" && s.status == "confirmed");

        // SAFETY: valid MFT.
        let info = unsafe { transform.GetOutputStreamInfo(output_id)? };
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        setup.provides_output_samples = provides_samples;
        // SAFETY: valid MFT; streaming messages carry no pointers.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        let sync = software.then(|| {
            let (tx, rx) = mpsc::channel();
            SyncSide {
                tx: Mutex::new(Some(tx)),
                rx: Mutex::new(Some(rx)),
                readbacks: FrameReadbacks::new(gpu, p.width, p.height),
                flushes: Arc::default(),
            }
        });
        guard.disarm();
        Ok(Self {
            activate,
            transform,
            codec_api,
            events,
            input_id,
            output_id,
            provides_samples,
            output_buffer_size: info.cbSize.max(p.width * p.height * 3 / 2),
            setup,
            closing: Arc::default(),
            sync,
            rate: Mutex::new(software::RateInEffect {
                mean: p.bitrate,
                peak: p.max_bitrate,
            }),
            peak: p.max_bitrate.map(|peak| (p.bitrate, peak)),
            last_rate: Mutex::default(),
            hardware_retry: None,
            _manager: manager,
        })
    }

    /// One input from `texture` (NV12, on the encoder's device, at the encoder's size): for a
    /// hardware encoder a sample that wraps it; for the software encoder the texture itself,
    /// which `process_input` copies only once the input is taken, so an input that is refused
    /// costs nothing. Neither waits for the GPU. A texture of another size or format than the
    /// software encoder's is an error `is_wrong_frame` recognises: no later frame would fit
    /// either.
    pub fn sample(
        &self,
        texture: &ID3D11Texture2D,
        time_100ns: i64,
        duration_100ns: i64,
    ) -> Result<Sample> {
        if let Some(sync) = &self.sync {
            if !sync.readbacks.fits(texture) {
                return Err(Error::new(
                    MF_E_INVALIDMEDIATYPE,
                    "the frame is not NV12 at the encoder's size",
                ));
            }
            let frame = PendingFrame {
                texture: texture.clone(),
                time_100ns,
                duration_100ns,
            };
            return Ok(Sample(SampleKind::Readback(Mutex::new(Some(frame)))));
        }
        // SAFETY: valid texture on the device the MFT was given; the buffer holds a reference.
        let buffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)? };
        if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
            // SAFETY: valid buffers.
            unsafe {
                let len = b2.GetContiguousLength()?;
                buffer.SetCurrentLength(len)?;
            }
        }
        // SAFETY: creates a sample and attaches the buffer; plain time values.
        let sample = unsafe {
            let s = MFCreateSample()?;
            s.AddBuffer(&buffer)?;
            s.SetSampleTime(time_100ns)?;
            s.SetSampleDuration(duration_100ns)?;
            s
        };
        Ok(Sample(SampleKind::Surface(sample)))
    }

    /// The SPS and PPS the current output type carries (`MF_MT_MPEG_SEQUENCE_HEADER`, Annex-B),
    /// for an encoder that does not repeat them in its keyframes. Call it on the event thread
    /// (for a synchronous MFT that is the one thread that may).
    pub fn sequence_header(&self) -> Option<Vec<u8>> {
        // SAFETY: valid MFT; the blob is copied into a buffer of the size MF reports, and only the
        // bytes it wrote are kept.
        unsafe {
            let t = self.transform.GetOutputCurrentType(self.output_id).ok()?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            let mut buf = vec![0u8; size as usize];
            let mut written = 0u32;
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut written))
                .ok()?;
            buf.truncate(written as usize);
            (!buf.is_empty()).then_some(buf)
        }
    }

    /// Whether `shutdown` has begun: MFT calls that fail now fail because of it.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Asks for an IDR on the next input. A synchronous MFT applies it on its pump thread, right
    /// before the input that follows; a refusal there is reported as `MfEvent::Note`.
    pub fn force_keyframe(&self) -> Result<()> {
        let api = self.codec_api.as_ref().ok_or_else(Error::empty)?;
        if let Some(sync) = &self.sync {
            return sync.send(Cmd::ForceKeyframe);
        }
        set_codec_value(api, &CODECAPI_AVEncVideoForceKeyFrame, 1)
    }

    /// The new mean bitrate. A session with a peak (`AVEncCommonMaxBitRate`: the software
    /// encoder's peak-constrained VBR) gets its peak moved with it, at the same multiple of the
    /// mean and in the order that keeps the mean under the peak at each step
    /// (`software::peak_before_mean`). Both values are then read back.
    ///
    /// An asynchronous MFT is set here: an error means it refused, and `last_rate` has the
    /// readback. A synchronous MFT is set on its pump thread, before the next input: `Ok` then
    /// means queued, and the outcome, refusals included, arrives as `MfEvent::Rate`.
    pub fn set_bitrate(&self, bitrate: u32) -> Result<()> {
        let api = self.codec_api.as_ref().ok_or_else(Error::empty)?;
        if let Some(sync) = &self.sync {
            return sync.send(Cmd::Bitrate(bitrate));
        }
        let change = {
            let mut rate = self.rate.lock().unwrap_or_else(|p| p.into_inner());
            let change = apply_rate(api, *rate, bitrate, self.peak);
            *rate = software::RateInEffect {
                mean: change.mean_in_effect,
                peak: change.peak_in_effect,
            };
            change
        };
        let refused = change.refused.join("; ");
        *self.last_rate.lock().unwrap_or_else(|p| p.into_inner()) = Some(change);
        if refused.is_empty() {
            Ok(())
        } else {
            Err(Error::new(E_FAIL, refused))
        }
    }

    /// Makes a synchronous MFT's pump report `MfEvent::RetryHardware` once, `after` from when
    /// `event_pump` is called: a stopgap software session (`HardwareSkip::Failed`) then ends, so
    /// the stream rebuilds it and hardware is tried again. No effect on an asynchronous MFT.
    pub fn retry_hardware_after(&mut self, after: Duration) {
        self.hardware_retry = Some(after);
    }

    /// An asynchronous MFT's last `set_bitrate`, as asked and as read back. `None` before the
    /// first, and for a synchronous MFT (see `MfEvent::Rate`).
    pub fn last_rate(&self) -> Option<RateChange> {
        self.last_rate
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// `ProcessInput`; call only with a `METransformNeedInput` credit. For a synchronous MFT
    /// this records the copy of the frame into a staging texture (no wait) and queues the input
    /// for the pump thread, which reads the frame back and encodes it.
    pub fn process_input(&self, sample: &Sample) -> Result<()> {
        match (&sample.0, &self.sync) {
            // SAFETY: valid MFT and sample; the caller holds a NeedInput credit.
            (SampleKind::Surface(sample), None) => unsafe {
                self.transform.ProcessInput(self.input_id, sample, 0)
            },
            (SampleKind::Readback(frame), Some(sync)) => {
                let frame = frame.lock().unwrap_or_else(|p| p.into_inner()).take();
                let frame = frame.ok_or_else(|| Error::new(E_FAIL, "the input was fed already"))?;
                sync.send(Cmd::Input(SyncInput {
                    copy: sync.readbacks.copy(&frame.texture)?,
                    time_100ns: frame.time_100ns,
                    duration_100ns: frame.duration_100ns,
                    flushes: sync.flushes.load(Ordering::Acquire),
                }))
            }
            _ => Err(Error::new(E_FAIL, "the input is another encoder's")),
        }
    }

    /// Discards every pending input and output (`MFT_MESSAGE_COMMAND_FLUSH`). For a synchronous
    /// MFT the pump thread does it, after the frame it is encoding; this waits for its answer.
    pub fn flush(&self) -> Result<()> {
        if let Some(sync) = &self.sync {
            // Inputs queued before this are discarded unencoded.
            sync.flushes.fetch_add(1, Ordering::AcqRel);
            let (done, answer) = mpsc::channel();
            if sync.send(Cmd::Flush(done)).is_ok() {
                let _ = answer.recv_timeout(SYNC_FLUSH_WAIT);
            }
            return Ok(());
        }
        // SAFETY: valid MFT; the message carries no pointer.
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
    }

    /// End of stream, then drain: remaining outputs and `METransformDrainComplete` follow. A
    /// synchronous MFT is drained by its pump thread (`MFT_MESSAGE_COMMAND_DRAIN`, then
    /// `ProcessOutput` until it needs more input), which reports the frames it held back as
    /// outputs, then `MfEvent::DrainComplete`, and goes on taking input. That pump also drains
    /// by itself after any input that gave no output (an encoder whose low-latency mode is not
    /// in effect holds a frame back), so a still screen's last frame comes out without this.
    pub fn drain(&self) -> Result<()> {
        if let Some(sync) = &self.sync {
            return sync.send(Cmd::Drain);
        }
        // SAFETY: valid MFT; the messages carry no pointer.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
        }
    }

    /// The handle the event thread uses. A synchronous MFT has one pump: a second handle
    /// reports `Shutdown` at once.
    pub fn event_pump(&self) -> EventPump {
        EventPump {
            transform: self.transform.clone(),
            events: self.events.clone(),
            output_id: self.output_id,
            provides_samples: self.provides_samples,
            output_buffer_size: self.output_buffer_size,
            closing: self.closing.clone(),
            sync: self.sync.as_ref().map(|sync| SyncPump {
                rx: sync.rx.lock().unwrap_or_else(|p| p.into_inner()).take(),
                codec_api: self.codec_api.clone(),
                input_id: self.input_id,
                frame_len: sync.readbacks.frame_len(),
                flushes: sync.flushes.clone(),
                // The first input needs no event before it.
                need_input: Cell::new(true),
                draining: Cell::new(false),
                outputs: Cell::new(0),
                drained: Cell::new(false),
                drain_noted: Cell::new(false),
                drain_asked: Cell::new(false),
                pending: Cell::new(0),
                pending_noted: Cell::new(false),
                rate: Cell::new(*self.rate.lock().unwrap_or_else(|p| p.into_inner())),
                peak: self.peak,
                retry_at: Cell::new(self.hardware_retry.map(|after| Instant::now() + after)),
            }),
        }
    }

    /// Shuts the MFT down: a blocked `GetEvent` on the event thread returns `MF_E_SHUTDOWN`.
    /// Idempotent. It can block (the driver releases its session): never call it on a stream
    /// executor. A synchronous MFT is not touched from here: its channel is closed, so its pump
    /// thread ends the stream after the frame it is encoding and reports `Shutdown`.
    pub fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        if let Some(sync) = &self.sync {
            drop(sync.tx.lock().unwrap_or_else(|p| p.into_inner()).take());
            return;
        }
        // SAFETY: valid MFT; the message carries no pointer. Errors are irrelevant at shutdown.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        if let Some(activate) = &self.activate {
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                // SAFETY: valid interface.
                let _ = unsafe { s.Shutdown() };
            }
            // SAFETY: valid activation object; releases the MFT's resources.
            let _ = unsafe { activate.ShutdownObject() };
        } else {
            shut_down(None, &self.transform);
        }
    }
}

/// What the event thread reports.
#[derive(Debug)]
pub enum MfEvent {
    NeedInput,
    Output(Output),
    DrainComplete,
    /// `ProcessOutput` produced nothing (a format change was adopted, or no sample).
    NoOutput,
    /// A failed event status, a failed `ProcessOutput`, or a `GetEvent` that kept failing: the
    /// session cannot go on.
    Failed(Failure),
    Other(u32),
    /// A synchronous MFT refused a keyframe request on its pump thread, or held a frame back
    /// and was drained; the session goes on.
    Note(String),
    /// A synchronous MFT's bitrate was changed on its pump thread: as asked, as read back, and
    /// what it refused.
    Rate(RateChange),
    /// A stopgap software session's time is up (`Encoder::retry_hardware_after`): end it, so
    /// the stream rebuilds the encoder and tries hardware first again.
    RetryHardware,
    Shutdown,
}

/// Why a session failed.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    /// The GPU device was removed, reset or hung.
    pub device_lost: bool,
}

impl Failure {
    pub fn new(code: HRESULT, message: String) -> Self {
        Self {
            message,
            device_lost: is_device_lost(code),
        }
    }
}

/// Consecutive `GetEvent` failures before the pump gives up, and the pause between them, so a
/// failing generator cannot spin the event thread.
const GET_EVENT_ATTEMPTS: u32 = 5;
const GET_EVENT_RETRY: std::time::Duration = std::time::Duration::from_millis(20);

/// One access unit, Annex-B as the MFT wrote it.
#[derive(Debug)]
pub struct Output {
    pub bytes: Vec<u8>,
    pub time_100ns: i64,
    /// `MFSampleExtension_CleanPoint`.
    pub keyframe: bool,
    /// `ProcessOutput` returned (H4).
    pub h4_ns: u64,
}

/// The MFT's event generator and output path, moved to the event thread.
pub struct EventPump {
    transform: IMFTransform,
    /// `None` for a synchronous MFT.
    events: Option<IMFMediaEventGenerator>,
    output_id: u32,
    provides_samples: bool,
    output_buffer_size: u32,
    closing: Arc<AtomicBool>,
    /// `Some` for a synchronous MFT.
    sync: Option<SyncPump>,
}

/// The pump thread's side of a synchronous MFT.
struct SyncPump {
    /// `None` in a second handle (`Encoder::event_pump`).
    rx: Option<mpsc::Receiver<Cmd>>,
    codec_api: Option<ICodecAPI>,
    input_id: u32,
    /// Bytes of one NV12 frame.
    frame_len: usize,
    flushes: Arc<AtomicU64>,
    /// `NeedInput` is due: at the start, and after each input once its output has been taken.
    need_input: Cell<bool>,
    /// An input went in: collect output until the MFT asks for more input.
    draining: Cell<bool>,
    /// Outputs collected since the last input.
    outputs: Cell<u32>,
    /// The MFT was told to drain since the last input.
    drained: Cell<bool>,
    /// The note about a held-back frame was given.
    drain_noted: Cell<bool>,
    /// `Encoder::drain` asked for this drain: `DrainComplete` follows its last output.
    drain_asked: Cell<bool>,
    /// Pulls in a row that adopted a new output type and gave nothing definite.
    pending: Cell<u32>,
    /// The note about giving up on those was given.
    pending_noted: Cell<bool>,
    /// The mean and peak in effect, and the session's first mean and peak (`Encoder::peak`).
    rate: Cell<software::RateInEffect>,
    peak: Option<(u32, u32)>,
    /// When a stopgap session reports `RetryHardware` (`Encoder::retry_hardware_after`).
    retry_at: Cell<Option<Instant>>,
}

// SAFETY: asynchronous MFTs are free-threaded (see `Encoder`), and
// IMFMediaEventGenerator::GetEvent is designed to block on a worker thread. A synchronous MFT's
// pump is moved to the one thread that then makes every call to that MFT.
unsafe impl Send for EventPump {}

/// Sets a `VT_UI4` codec property.
fn set_codec_value(api: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    let v = variant(Val::U32(value));
    // SAFETY: valid ICodecAPI; the GUID pointer is valid for the call and VT_UI4 owns no memory.
    unsafe { api.SetValue(key, &v) }
}

/// Reads a codec property back as text.
fn read_codec_value(api: &ICodecAPI, key: &GUID) -> Option<String> {
    // SAFETY: valid ICodecAPI; the GUID pointer is valid for the call.
    let mut v = unsafe { api.GetValue(key) }.ok()?;
    let text = read_variant(&v);
    // SAFETY: a VARIANT returned to us; clearing frees nothing for integer types and is
    // required for any other.
    let _ = unsafe { VariantClear(&mut v) };
    text
}

/// Changes the mean bitrate from the pair in effect (`now`) to `mean` and, for a session with a
/// peak (`peak`: its first mean and peak), the peak with it, in the order that keeps the pair
/// valid (`software::change_rate`); then reads both back. A rising rate whose new peak is refused
/// gets a mean no higher than the peak in effect, and a falling one whose mean is refused keeps
/// its peak, both said in `refused`. The pair in effect afterwards counts only the values the
/// encoder took. Call it on a thread that may call the MFT.
fn apply_rate(
    api: &ICodecAPI,
    now: software::RateInEffect,
    mean: u32,
    peak: Option<(u32, u32)>,
) -> RateChange {
    let new_peak =
        peak.map(|(first_mean, first_peak)| software::scaled_peak(mean, first_mean, first_peak));
    let max = &CODECAPI_AVEncCommonMaxBitRate;
    let mean_key = &CODECAPI_AVEncCommonMeanBitRate;
    let mut refused = Vec::new();
    let mut mean_asked = None;
    let mut mean_refused = false;
    let after = software::change_rate(now, mean, new_peak, |value, v| {
        let (key, name) = match value {
            software::RateValue::Mean => {
                mean_asked = Some(v);
                (mean_key, "AVEncCommonMeanBitRate")
            }
            software::RateValue::Peak => (max, "AVEncCommonMaxBitRate"),
        };
        match set_codec_value(api, key, v) {
            Ok(()) => true,
            Err(e) => {
                mean_refused |= value == software::RateValue::Mean;
                refused.push(format!("{name} {v} refused: {e}"));
                false
            }
        }
    });
    if let Some(held) = mean_asked.filter(|held| *held != mean) {
        refused.push(format!(
            "AVEncCommonMeanBitRate held at {held}, the peak still in effect"
        ));
    }
    if let (Some(p), Some(old)) = (new_peak, now.peak)
        && after.peak != Some(p)
        && !software::peak_before_mean(now.mean, mean)
        && mean_refused
    {
        refused.push(format!(
            "AVEncCommonMaxBitRate {p} not set, left at {old}: the lower mean was refused"
        ));
    }
    RateChange {
        mean,
        peak: new_peak,
        mean_readback: read_codec_value(api, mean_key),
        peak_readback: new_peak.and_then(|_| read_codec_value(api, max)),
        refused,
        mean_in_effect: after.mean,
        peak_in_effect: after.peak,
    }
}

/// Whether `sample` refused a frame because it is not the encoder's size or format.
pub fn is_wrong_frame(e: &Error) -> bool {
    e.code() == MF_E_INVALIDMEDIATYPE
}

impl EventPump {
    /// Blocks until the next event (never call on the executor).
    pub fn next(&self) -> MfEvent {
        match (&self.sync, &self.events) {
            (Some(sync), _) => self.next_sync(sync),
            (None, Some(events)) => self.next_event(events),
            (None, None) => MfEvent::Shutdown,
        }
    }

    /// A synchronous MFT's turn: the next thing asked of it, done here. An input is read back
    /// and fed, then its output is reported, then `NeedInput`: one frame in the MFT at a time,
    /// so the frames the stream offers meanwhile are held one deep or refused, never queued.
    fn next_sync(&self, sync: &SyncPump) -> MfEvent {
        let closing = || self.closing.load(Ordering::Acquire);
        let set = |key: &GUID, value: u32, name: &str| match &sync.codec_api {
            Some(api) => set_codec_value(api, key, value)
                .err()
                .map(|e| MfEvent::Note(format!("{name} refused: {e}"))),
            None => None,
        };
        loop {
            if sync.draining.get() {
                let pulled = match self.process_output() {
                    // The output type changed and the call after it gave nothing definite: the
                    // MFT may still hold a frame, so this is not "needs more input". Ask again,
                    // a few times, before taking it at its word.
                    Ok(Pulled::Pending) => {
                        let tries = sync.pending.get() + 1;
                        if tries < SYNC_PENDING_PULLS {
                            sync.pending.set(tries);
                            continue;
                        }
                        sync.pending.set(0);
                        if !sync.pending_noted.replace(true) {
                            return MfEvent::Note(format!(
                                "the software encoder changed its output type and gave nothing \
                                 in {SYNC_PENDING_PULLS} calls after: taken as having nothing more"
                            ));
                        }
                        Ok(None)
                    }
                    Ok(Pulled::Output(o)) => Ok(Some(o)),
                    Ok(Pulled::Nothing) => Ok(None),
                    Err(e) => Err(e),
                };
                sync.pending.set(0);
                match pulled {
                    Ok(Some(o)) => {
                        sync.outputs.set(sync.outputs.get() + 1);
                        return MfEvent::Output(o);
                    }
                    // The input gave no output: the MFT holds its frame back (low-latency mode
                    // is not in effect), and on a still screen no later input would bring it
                    // out. Drain, once per input, and collect what comes.
                    Ok(None) if sync.outputs.get() == 0 && !sync.drained.replace(true) => {
                        // SAFETY: valid MFT; the message carries no pointer.
                        let drain =
                            unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };
                        if drain.is_err() {
                            sync.draining.set(false);
                        }
                        if !sync.drain_noted.replace(true) {
                            return MfEvent::Note(match drain {
                                Ok(()) => "the software encoder held a frame back (low-latency \
                                           mode is not in effect): drained after each such input"
                                    .into(),
                                Err(e) => format!(
                                    "the software encoder held a frame back and refused to \
                                     drain: {e}"
                                ),
                            });
                        }
                    }
                    // `MF_E_TRANSFORM_NEED_MORE_INPUT`: everything the MFT held is out.
                    Ok(None) => {
                        sync.draining.set(false);
                        if sync.drain_asked.replace(false) {
                            return MfEvent::DrainComplete;
                        }
                    }
                    Err(_) if closing() => return MfEvent::Shutdown,
                    Err(e) => {
                        sync.draining.set(false);
                        sync.drain_asked.set(false);
                        return MfEvent::Failed(Failure::new(
                            e.code(),
                            format!("ProcessOutput: {e}"),
                        ));
                    }
                }
            }
            if sync.need_input.replace(false) {
                return MfEvent::NeedInput;
            }
            let retry_in = sync
                .retry_at
                .get()
                .map(|at| at.saturating_duration_since(Instant::now()));
            if retry_in.is_some_and(|left| left.is_zero()) && !closing() {
                sync.retry_at.set(None);
                return MfEvent::RetryHardware;
            }
            // `shutdown` closes the channel; what was queued before it is not worth encoding.
            let cmd = match (&sync.rx, retry_in) {
                (Some(rx), Some(left)) => match rx.recv_timeout(left) {
                    Ok(cmd) => Some(cmd),
                    // The stopgap's time is up: checked at the top of the next turn.
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => None,
                },
                (Some(rx), None) => rx.recv().ok(),
                (None, _) => None,
            };
            let Some(cmd) = cmd.filter(|_| !closing()) else {
                // End the stream on this thread, the MFT's only caller.
                // SAFETY: valid MFT; the message carries no pointer. Errors are irrelevant now.
                unsafe {
                    let _ = self
                        .transform
                        .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                }
                return MfEvent::Shutdown;
            };
            match cmd {
                Cmd::ForceKeyframe => {
                    let key = &CODECAPI_AVEncVideoForceKeyFrame;
                    if let Some(note) = set(key, 1, "AVEncVideoForceKeyFrame") {
                        return note;
                    }
                }
                Cmd::Bitrate(bitrate) => {
                    if let Some(api) = &sync.codec_api {
                        let change = apply_rate(api, sync.rate.get(), bitrate, sync.peak);
                        sync.rate.set(software::RateInEffect {
                            mean: change.mean_in_effect,
                            peak: change.peak_in_effect,
                        });
                        return MfEvent::Rate(change);
                    }
                }
                Cmd::Drain => {
                    // SAFETY: valid MFT; the message carries no pointer.
                    let drain =
                        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) };
                    match drain {
                        // Collect until the MFT needs more input, then `DrainComplete`.
                        Ok(()) => {
                            sync.drained.set(true);
                            sync.drain_asked.set(true);
                            sync.draining.set(true);
                        }
                        Err(e) => {
                            return MfEvent::Note(format!(
                                "the software encoder refused to drain: {e}"
                            ));
                        }
                    }
                }
                Cmd::Flush(done) => {
                    // SAFETY: valid MFT; the message carries no pointer.
                    unsafe {
                        let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                    }
                    sync.draining.set(false);
                    sync.drain_asked.set(false);
                    let _ = done.send(());
                }
                Cmd::Input(input) => {
                    // The input's credit comes back whatever becomes of it.
                    sync.need_input.set(true);
                    if input.flushes != sync.flushes.load(Ordering::Acquire) {
                        // Flushed before its turn: not encoded.
                        continue;
                    }
                    match self.feed_sync(sync, input) {
                        Ok(()) => {
                            sync.outputs.set(0);
                            sync.drained.set(false);
                            sync.draining.set(true);
                        }
                        Err(_) if closing() => return MfEvent::Shutdown,
                        Err(e) => {
                            return MfEvent::Failed(Failure::new(
                                e.code(),
                                format!("software encoder input: {e}"),
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Reads `input`'s frame back into a memory buffer (waiting for the GPU to finish it) and
    /// gives it to the synchronous MFT.
    fn feed_sync(&self, sync: &SyncPump, input: SyncInput) -> Result<()> {
        let len = u32::try_from(sync.frame_len).map_err(|_| Error::from(E_FAIL))?;
        // SAFETY: creates a memory buffer of `len` bytes, 64-byte aligned for the encoder.
        let buffer = unsafe { MFCreateAlignedMemoryBuffer(len, MF_64_BYTE_ALIGNMENT)? };
        let mut ptr = std::ptr::null_mut();
        let mut max = 0u32;
        // SAFETY: valid buffer; the out pointers are valid locals.
        unsafe { buffer.Lock(&mut ptr, Some(&mut max), None)? };
        let read = if ptr.is_null() || max < len {
            Err(Error::new(E_FAIL, "the input buffer is too small"))
        } else {
            // SAFETY: Lock succeeded, so `ptr` points at `max >= len` writable bytes that
            // nothing else uses until Unlock below; the slice does not outlive this block.
            let frame = unsafe { std::slice::from_raw_parts_mut(ptr, sync.frame_len) };
            input.copy.read_into(frame)
        };
        // SAFETY: balances the successful Lock.
        let unlocked = unsafe { buffer.Unlock() };
        // The staging texture goes back to the pool before the encode.
        drop(input.copy);
        read?;
        unlocked?;
        // SAFETY: valid buffer, sample and MFT; plain values. This thread is the only caller
        // of the MFT, and it feeds it only after collecting the previous input's output.
        unsafe {
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(input.time_100ns)?;
            sample.SetSampleDuration(input.duration_100ns)?;
            self.transform.ProcessInput(sync.input_id, &sample, 0)
        }
    }

    /// An asynchronous MFT's next event.
    fn next_event(&self, events: &IMFMediaEventGenerator) -> MfEvent {
        let closing = || self.closing.load(Ordering::Acquire);
        let mut attempts = 0;
        let event = loop {
            // SAFETY: valid generator; flags 0 = blocking.
            match unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
                Ok(e) => break e,
                Err(e) if e.code() == MF_E_SHUTDOWN || closing() => return MfEvent::Shutdown,
                Err(e) => {
                    attempts += 1;
                    if attempts >= GET_EVENT_ATTEMPTS {
                        return MfEvent::Failed(Failure::new(
                            e.code(),
                            format!("GetEvent failed {attempts} times: {e}"),
                        ));
                    }
                    std::thread::sleep(GET_EVENT_RETRY);
                }
            }
        };
        // SAFETY: valid event.
        let ty = unsafe { event.GetType() }.unwrap_or(0);
        // SAFETY: valid event.
        let status: HRESULT = unsafe { event.GetStatus() }.unwrap_or(HRESULT(0));
        if status.is_err() {
            if closing() {
                return MfEvent::Shutdown;
            }
            return MfEvent::Failed(Failure::new(status, format!("event {ty} status {status}")));
        }
        let ty = MF_EVENT_TYPE(ty as i32);
        if ty == METransformNeedInput {
            MfEvent::NeedInput
        } else if ty == METransformHaveOutput {
            match self.process_output() {
                Ok(Pulled::Output(o)) => MfEvent::Output(o),
                // The next METransformHaveOutput brings what is pending.
                Ok(Pulled::Nothing | Pulled::Pending) => MfEvent::NoOutput,
                // A HaveOutput queued before END_STREAMING fails once the MFT is shut down
                // (E_UNEXPECTED): the stream is closing, so it is not reported as an error.
                Err(_) if closing() => MfEvent::Shutdown,
                Err(e) => MfEvent::Failed(Failure::new(e.code(), format!("ProcessOutput: {e}"))),
            }
        } else if ty == METransformDrainComplete {
            MfEvent::DrainComplete
        } else {
            MfEvent::Other(ty.0 as u32)
        }
    }

    /// `ProcessOutput` for a `METransformHaveOutput`, or a synchronous MFT's pull. On
    /// `MF_E_TRANSFORM_STREAM_CHANGE` the new output type is adopted and `ProcessOutput` called
    /// again, as MF's contract asks. Quick Sync answers that retry with E_UNEXPECTED (or "need
    /// more input") and sends the pending frame with its next `METransformHaveOutput`: both mean
    /// "wait for the event", not an error, and are `Pulled::Pending`, as is a second type change.
    fn process_output(&self) -> Result<Pulled> {
        match self.process_output_once()? {
            Step::Output(o) => Ok(Pulled::Output(o)),
            Step::Nothing => Ok(Pulled::Nothing),
            Step::StreamChange => match self.process_output_once() {
                Ok(Step::Output(o)) => Ok(Pulled::Output(o)),
                Ok(Step::Nothing | Step::StreamChange) => Ok(Pulled::Pending),
                Err(e) if e.code() == E_UNEXPECTED => Ok(Pulled::Pending),
                Err(e) => Err(e),
            },
        }
    }

    fn process_output_once(&self) -> Result<Step> {
        let sample = if self.provides_samples {
            None
        } else {
            // SAFETY: creates a sample with a memory buffer of the size the MFT asked for.
            unsafe {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_buffer_size)?)?;
                Some(s)
            }
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output_id,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: valid MFT; `buffers` is a valid one-element array the MFT fills.
        let r = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let h4_ns = now_ns();
        let [b] = buffers;
        // Both fields hold owned references now (ours, or the MFT's); they drop here.
        let sample = ManuallyDrop::into_inner(b.pSample);
        drop(ManuallyDrop::into_inner(b.pEvents));
        match r {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // SAFETY: valid MFT; adopt the encoder's new output type.
                unsafe {
                    let t = self.transform.GetOutputAvailableType(self.output_id, 0)?;
                    self.transform.SetOutputType(self.output_id, &t, 0)?;
                }
                return Ok(Step::StreamChange);
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Step::Nothing),
            Err(e) => {
                return Err(Error::new(
                    e.code(),
                    format!(
                        "{} (status {status:#x}, provides samples {})",
                        e.message(),
                        self.provides_samples
                    ),
                ));
            }
        }
        let Some(sample) = sample else {
            return Ok(Step::Nothing);
        };
        // SAFETY: valid sample; the contiguous buffer is locked only while copied.
        let (bytes, time_100ns, keyframe) = unsafe {
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buf.Unlock()?;
            let time = sample.GetSampleTime().unwrap_or(-1);
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
            (bytes, time, key)
        };
        Ok(Step::Output(Output {
            bytes,
            time_100ns,
            keyframe,
            h4_ns,
        }))
    }
}

/// What `EventPump::process_output` gave.
enum Pulled {
    Output(Output),
    /// No output: the MFT needs more input (or gave no sample).
    Nothing,
    /// The output type changed and the call after it gave nothing definite: a frame may still
    /// come (with the next event, or the next call for a synchronous MFT).
    Pending,
}

/// What one `ProcessOutput` call gave.
enum Step {
    Output(Output),
    Nothing,
    StreamChange,
}
