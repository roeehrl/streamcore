//! DXGI Desktop Duplication of one output (`IDXGIOutputDuplication`), on the stream's device: the
//! output's desktop image as a texture of that device, and the pointer's position and shape.
//!
//! Duplication works only on the adapter that drives the output, so the output is looked for
//! among the device's adapter's own outputs. The image comes as the panel scans it out, so a
//! rotated output is refused rather than delivered on its side. A frame acquired must be
//! released before the next is acquired: the caller copies what it needs, then releases.

use super::com::qpc_ticks_to_ns;
use super::d3d::{Gpu, PhysicalPixels};
use crate::pointer::PointerShape;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIOutput, IDXGIOutput1,
    IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::{Error, Interface};

/// `--fail-dxgi`: the `HRESULT` every duplication made fails with (0: none), and how many more
/// fail (`u32::MAX`: every one).
static FAIL_CODE: AtomicU32 = AtomicU32::new(0);
static FAIL_LEFT: AtomicU32 = AtomicU32::new(0);

/// Test hook (the bench's `--fail-dxgi`): the next `count` duplications (`None`: all of them,
/// also the ones made again after `DXGI_ERROR_ACCESS_LOST`) fail with `code` instead of being
/// made, so the move to GDI, and the return from it, can be exercised where duplication works.
///
/// It is process-wide, unlike `WgcCapture::inject_wgc_failure`: it holds for every duplication
/// this process makes from then on, of any capture, backend or display, and `count` is shared
/// by all of them. Only the bench sets it, once, before anything is captured; a host never
/// calls it.
pub fn fail_duplication(code: u32, count: Option<u32>) {
    FAIL_LEFT.store(count.unwrap_or(u32::MAX), Ordering::Relaxed);
    FAIL_CODE.store(code, Ordering::Relaxed);
}

/// The failure injected into this duplication, if any (one used up).
fn injected_failure() -> Option<u32> {
    let code = FAIL_CODE.load(Ordering::Relaxed);
    if code == 0 {
        return None;
    }
    FAIL_LEFT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| match left {
            0 => None,
            u32::MAX => Some(u32::MAX),
            n => Some(n - 1),
        })
        .ok()
        .map(|_| code)
}

/// Why an output could not be duplicated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// The output is not one of the device's adapter's.
    OtherAdapter,
    /// The output is rotated.
    Rotated,
    /// The `HRESULT` of the failed call.
    Code(u32),
}

fn code(e: &Error) -> u32 {
    e.code().0 as u32
}

fn upright(rotation: DXGI_MODE_ROTATION) -> bool {
    rotation == DXGI_MODE_ROTATION_IDENTITY || rotation == DXGI_MODE_ROTATION_UNSPECIFIED
}

/// The pointer as one frame reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PointerPlace {
    /// The shape's top-left corner in the output's pixels.
    pub at: (i32, i32),
    pub visible: bool,
}

/// One acquired frame. Its texture is the duplication's own: copy it before `release`.
pub struct Frame {
    pub texture: ID3D11Texture2D,
    /// The desktop image changed since the last frame (not only the pointer). The texture is the
    /// duplication's desktop image either way.
    pub new_image: bool,
    /// When the image was presented, on the QPC clock in ns; `None` when it did not change.
    pub present_ns: Option<u64>,
    /// The pointer moved or was shown or hidden.
    pub pointer: Option<PointerPlace>,
    /// The pointer has a new shape.
    pub shape: Option<PointerShape>,
}

pub struct Duplication {
    dupl: IDXGIOutputDuplication,
    size: (u32, u32),
    held: bool,
}

/// The output of `gpu`'s adapter whose monitor is `hmonitor`.
fn find_output(gpu: &Gpu, hmonitor: usize) -> Result<Option<IDXGIOutput>, OpenError> {
    for index in 0.. {
        // SAFETY: valid adapter; DXGI_ERROR_NOT_FOUND ends the list.
        let output = match unsafe { gpu.adapter.EnumOutputs(index) } {
            Ok(o) => o,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => return Ok(None),
            Err(e) => return Err(OpenError::Code(code(&e))),
        };
        // SAFETY: valid output; returns a plain struct.
        let desc = unsafe { output.GetDesc() }.map_err(|e| OpenError::Code(code(&e)))?;
        if desc.Monitor.0 as usize == hmonitor {
            if !upright(desc.Rotation) {
                return Err(OpenError::Rotated);
            }
            return Ok(Some(output));
        }
    }
    Ok(None)
}

impl Duplication {
    /// Duplicates the output whose monitor is `hmonitor` on `gpu`'s device, asking for BGRA
    /// (`DuplicateOutput1`, which converts another desktop format such as an HDR desktop's), or
    /// with `DuplicateOutput` where that is not available.
    pub fn open(gpu: &Gpu, hmonitor: usize) -> Result<Self, OpenError> {
        if let Some(code) = injected_failure() {
            return Err(OpenError::Code(code));
        }
        // Duplication of a scaled display needs a per-monitor-aware caller; this thread is one
        // while the duplication is made.
        let _physical = PhysicalPixels::new();
        let output = find_output(gpu, hmonitor)?.ok_or(OpenError::OtherAdapter)?;
        let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
        let first = output
            .cast::<IDXGIOutput5>()
            // SAFETY: valid output and device; the format slice lives across the call.
            .and_then(|o5| unsafe { o5.DuplicateOutput1(&gpu.device, 0, &formats) });
        let dupl = match first {
            Ok(d) => d,
            Err(first) => {
                let output1: IDXGIOutput1 =
                    output.cast().map_err(|_| OpenError::Code(code(&first)))?;
                // SAFETY: valid output and device.
                unsafe { output1.DuplicateOutput(&gpu.device) }
                    .map_err(|e| OpenError::Code(code(&e)))?
            }
        };
        // SAFETY: valid duplication; returns a plain struct.
        let desc = unsafe { dupl.GetDesc() };
        if !upright(desc.Rotation) {
            return Err(OpenError::Rotated);
        }
        Ok(Self {
            dupl,
            size: (desc.ModeDesc.Width, desc.ModeDesc.Height),
            held: false,
        })
    }

    /// The desktop image's size.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The next frame, waiting up to `timeout_ms`; `Ok(None)` when none came in that time. The
    /// previous frame is released first. An error is the `HRESULT`: `DXGI_ERROR_ACCESS_LOST`
    /// when the duplication must be made again (also for an image of another size than the
    /// duplication's, which a new duplication takes on), `DXGI_ERROR_UNSUPPORTED` for an image
    /// that is not BGRA (which a new duplication would not change).
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<Frame>, u32> {
        self.release();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid duplication with no frame held; both out pointers are live locals.
        let acquired = unsafe {
            self.dupl
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        match acquired {
            Ok(()) => self.held = true,
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(code(&e)),
        }
        let texture: ID3D11Texture2D = resource
            .ok_or_else(Error::empty)
            .and_then(|r| r.cast())
            .map_err(|e| code(&e))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; `desc` is a valid out pointer.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(DXGI_ERROR_UNSUPPORTED.0 as u32);
        }
        if (desc.Width, desc.Height) != self.size {
            return Err(DXGI_ERROR_ACCESS_LOST.0 as u32);
        }
        let shape = (info.PointerShapeBufferSize > 0)
            .then(|| self.pointer_shape(info.PointerShapeBufferSize))
            .flatten();
        let new_image = info.LastPresentTime != 0 || info.AccumulatedFrames > 0;
        Ok(Some(Frame {
            texture,
            new_image,
            present_ns: (info.LastPresentTime != 0).then(|| qpc_ticks_to_ns(info.LastPresentTime)),
            pointer: (info.LastMouseUpdateTime != 0).then_some(PointerPlace {
                at: (
                    info.PointerPosition.Position.x,
                    info.PointerPosition.Position.y,
                ),
                visible: info.PointerPosition.Visible.as_bool(),
            }),
            shape,
        }))
    }

    /// The pointer's new shape, `size` bytes as the frame announced; `None` if it cannot be read.
    fn pointer_shape(&self, size: u32) -> Option<PointerShape> {
        let mut data = vec![0u8; size as usize];
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: valid duplication with a frame held; `data` has `size` writable bytes, the
        // size passed, and the other out pointers are live locals.
        unsafe {
            self.dupl
                .GetFramePointerShape(size, data.as_mut_ptr().cast(), &mut required, &mut info)
        }
        .ok()?;
        data.truncate(required.min(size) as usize);
        PointerShape::new(info.Type, info.Width, info.Height, info.Pitch, data)
    }

    /// Hands the frame back to the duplication (after its texture was copied).
    pub fn release(&mut self) {
        if self.held {
            // SAFETY: valid duplication with a frame held.
            let _ = unsafe { self.dupl.ReleaseFrame() };
            self.held = false;
        }
    }
}

impl Drop for Duplication {
    fn drop(&mut self) {
        self.release();
    }
}
