//! DXGI adapter and output enumeration, the D3D11 device on a chosen adapter, NV12 textures, the
//! convert fence, barcode readback, whole-frame readback for the software encoder and the WinRT
//! interop for WGC.

use super::com::{Event, wait_handle};
use crate::software::{mapped_nv12_len, nv12_len, pack_nv12};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_ROTATION_ROTATE90, DISPLAYCONFIG_ROTATION_ROTATE180,
    DISPLAYCONFIG_ROTATION_ROTATE270, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, ERROR_SUCCESS};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FENCE_FLAG_NONE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext,
    ID3D11DeviceContext4, ID3D11Fence, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
    DXGI_ERROR_WAS_STILL_DRAWING, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIFactory4,
    IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR, MONITORINFO,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext,
};
use windows::core::{Error, Interface, PCWSTR, Result};

pub fn luid_to_u64(l: LUID) -> u64 {
    (u64::from(l.HighPart as u32) << 32) | u64::from(l.LowPart)
}

pub fn u64_to_luid(v: u64) -> LUID {
    LUID {
        LowPart: v as u32,
        HighPart: (v >> 32) as i32,
    }
}

fn wide(s: &[u16]) -> String {
    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

#[derive(Clone, Debug)]
pub struct OutputDesc {
    pub device_name: String,
    /// The monitor's rectangle in physical desktop pixels, whatever the host process's DPI
    /// awareness (read under a per-monitor-aware thread context; see `PhysicalPixels`).
    pub desktop: [i32; 4],
    pub attached: bool,
    /// HMONITOR value (process-local handle) for WGC's `CreateForMonitor`.
    pub hmonitor: usize,
    pub bits_per_color: u32,
    pub color_space: i32,
    pub refresh_hz: Option<f64>,
    /// The current mode's refresh rate as `QueryDisplayConfig` gives it (numerator,
    /// denominator: 59.94 Hz stays 60000/1001); `None` if it could not be read.
    pub refresh: Option<(u32, u32)>,
    /// Clockwise rotation of the desktop image against the panel's native scan-out, in degrees
    /// (0, 90, 180, 270), from the display path; 0 if it could not be read.
    pub rotation_deg: u16,
    /// The monitor's effective DPI (96 = 100 %); `None` if it could not be read.
    pub dpi: Option<u32>,
}

/// Sets this thread's DPI awareness to per-monitor (v2) until dropped, so desktop coordinates
/// read meanwhile are physical pixels. A host process may be DPI unaware or system aware, and
/// Windows then reports a scaled display's rectangle in scaled units (a 3840x2160 display at
/// 150 % reads as 2560x1440), while WGC delivers physical pixels.
pub struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    pub fn new() -> Self {
        // SAFETY: changes only this thread's awareness; the previous context is restored on drop.
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Default for PhysicalPixels {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: restores the context this thread had before `new`.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

/// The monitor rectangle in physical pixels (call under `PhysicalPixels`).
fn monitor_rect(hmonitor: HMONITOR) -> Option<[i32; 4]> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    // SAFETY: `info` is a valid MONITORINFO with cbSize set; a stale handle just fails.
    let ok = unsafe { GetMonitorInfoW(hmonitor, &mut info) };
    let r = info.rcMonitor;
    ok.as_bool().then_some([r.left, r.top, r.right, r.bottom])
}

/// The rectangle of the monitor `hmonitor` (an `OutputDesc::hmonitor`) now, as
/// `[left, top, right, bottom]` in physical desktop pixels; `None` for a monitor that is gone.
pub fn monitor_rect_now(hmonitor: usize) -> Option<[i32; 4]> {
    let _physical = PhysicalPixels::new();
    monitor_rect(HMONITOR(hmonitor as *mut c_void))
}

fn monitor_dpi(hmonitor: HMONITOR) -> Option<u32> {
    let (mut x, mut y) = (0u32, 0u32);
    // SAFETY: valid out pointers; a stale handle returns an error.
    unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.ok()?;
    (x > 0).then_some(x)
}

/// The active display path whose source is the GDI device `device_name`: its refresh rate
/// (numerator, denominator) and clockwise rotation in degrees.
pub fn display_path(device_name: &str) -> Option<((u32, u32), u16)> {
    let (mut paths, mut modes) = (0u32, 0u32);
    // SAFETY: valid out pointers.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }
        != ERROR_SUCCESS
    {
        return None;
    }
    let mut path_info = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode_info = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: the buffers hold `paths` and `modes` elements, the counts passed in; the call
    // writes back how many it filled.
    let r = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_info.as_mut_ptr(),
            &mut modes,
            mode_info.as_mut_ptr(),
            None,
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    path_info.truncate(paths as usize);
    path_info.into_iter().find_map(|p| {
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        name.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        name.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        name.header.adapterId = p.sourceInfo.adapterId;
        name.header.id = p.sourceInfo.id;
        // SAFETY: the header names a valid request type and the size of the enclosing struct.
        if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0
            || wide(&name.viewGdiDeviceName) != device_name
        {
            return None;
        }
        let t = p.targetInfo;
        let refresh = (t.refreshRate.Numerator, t.refreshRate.Denominator);
        let rotation = match t.rotation {
            DISPLAYCONFIG_ROTATION_ROTATE90 => 90,
            DISPLAYCONFIG_ROTATION_ROTATE180 => 180,
            DISPLAYCONFIG_ROTATION_ROTATE270 => 270,
            _ => 0,
        };
        Some((refresh, rotation))
    })
}

#[derive(Clone, Debug)]
pub struct AdapterDesc {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid: u64,
    pub dedicated_video_memory: u64,
    pub shared_system_memory: u64,
    pub software: bool,
    pub outputs: Vec<OutputDesc>,
}

fn refresh_hz(device_name: &[u16]) -> Option<f64> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..DEVMODEW::default()
    };
    // SAFETY: `device_name` is the NUL-terminated name from DXGI_OUTPUT_DESC; `mode` is a valid
    // DEVMODEW with dmSize set.
    let ok = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    (ok.as_bool() && mode.dmDisplayFrequency > 1).then_some(f64::from(mode.dmDisplayFrequency))
}

/// Every DXGI adapter with its outputs, in enumeration order.
pub fn enumerate_adapters() -> Result<Vec<AdapterDesc>> {
    let _physical = PhysicalPixels::new();
    // SAFETY: creates a factory object; no pointers involved.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut out = Vec::new();
    for index in 0.. {
        // SAFETY: valid factory; DXGI_ERROR_NOT_FOUND ends the list.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e),
        };
        // SAFETY: valid adapter; returns a plain struct.
        let desc = unsafe { adapter.GetDesc1()? };
        let mut outputs = Vec::new();
        for o in 0.. {
            // SAFETY: valid adapter; DXGI_ERROR_NOT_FOUND ends the list.
            let output = match unsafe { adapter.EnumOutputs(o) } {
                Ok(x) => x,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e),
            };
            // SAFETY: valid output; returns a plain struct.
            let d = unsafe { output.GetDesc()? };
            let (bits, cs) = match output.cast::<IDXGIOutput6>() {
                // SAFETY: valid IDXGIOutput6; returns a plain struct.
                Ok(o6) => unsafe { o6.GetDesc1() }
                    .map(|d1| (d1.BitsPerColor, d1.ColorSpace.0))
                    .unwrap_or((0, -1)),
                Err(_) => (0, -1),
            };
            let r = d.DesktopCoordinates;
            let device_name = wide(&d.DeviceName);
            let path = display_path(&device_name);
            outputs.push(OutputDesc {
                desktop: monitor_rect(d.Monitor).unwrap_or([r.left, r.top, r.right, r.bottom]),
                attached: d.AttachedToDesktop.as_bool(),
                hmonitor: d.Monitor.0 as usize,
                bits_per_color: bits,
                color_space: cs,
                refresh_hz: path
                    .and_then(|((num, den), _)| {
                        (num > 0 && den > 0).then(|| f64::from(num) / f64::from(den))
                    })
                    .or_else(|| refresh_hz(&d.DeviceName)),
                refresh: path.map(|(r, _)| r).filter(|(n, d)| *n > 0 && *d > 0),
                rotation_deg: path.map_or(0, |(_, r)| r),
                dpi: monitor_dpi(d.Monitor),
                device_name,
            });
        }
        out.push(AdapterDesc {
            index,
            name: wide(&desc.Description),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            luid: luid_to_u64(desc.AdapterLuid),
            dedicated_video_memory: desc.DedicatedVideoMemory as u64,
            shared_system_memory: desc.SharedSystemMemory as u64,
            software: desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            outputs,
        });
    }
    Ok(out)
}

/// The D3D11 device every stage of a stream uses: capture (the WGC frame pool), convert and the
/// encoder MFT (through its DXGI device manager). The immediate context is used from the
/// executor, the fence thread and the MFT's threads, so the device is multithread-protected
/// (`ID3D11Multithread::SetMultithreadProtected`): every context call takes the device lock.
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter: IDXGIAdapter1,
    pub luid: u64,
    pub name: String,
}

impl Gpu {
    /// The adapter's PCI vendor ID (0 when unknown).
    pub fn vendor_id(&self) -> u32 {
        // SAFETY: valid adapter; a plain struct read.
        unsafe { self.adapter.GetDesc1() }.map_or(0, |d| d.VendorId)
    }

    /// Creates a device on the adapter with `luid` (or the first adapter), with BGRA and video
    /// support, multithread-protected because the encoder MFT uses it from its own threads.
    pub fn create(luid: Option<u64>) -> Result<Self> {
        // SAFETY: creates a factory object; no pointers involved.
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1()? };
        let adapter: IDXGIAdapter1 = match luid {
            // SAFETY: valid factory; plain LUID argument.
            Some(l) => unsafe { factory.EnumAdapterByLuid(u64_to_luid(l))? },
            // SAFETY: valid factory.
            None => unsafe { factory.EnumAdapters1(0)? },
        };
        // SAFETY: valid adapter; returns a plain struct.
        let desc = unsafe { adapter.GetDesc1()? };
        let mut device = None;
        let mut context = None;
        // SAFETY: out pointers are valid locals; the feature-level slice lives across the call.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        let context = context.ok_or_else(windows::core::Error::empty)?;
        let mt: ID3D11Multithread = device.cast()?;
        // SAFETY: valid interface; plain BOOL argument. Must hold before the device is shared.
        let _ = unsafe { mt.SetMultithreadProtected(true) };
        // SAFETY: as above; reads the flag back.
        if !unsafe { mt.GetMultithreadProtected() }.as_bool() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "device is not multithread-protected",
            ));
        }
        Ok(Self {
            device,
            context,
            adapter,
            luid: luid_to_u64(desc.AdapterLuid),
            name: wide(&desc.Description),
        })
    }

    /// The device as WinRT `IDirect3DDevice` for the WGC frame pool.
    pub fn winrt_device(&self) -> Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: valid DXGI device; returns an owned WinRT object.
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
        inspectable.cast()
    }

    /// Creates an NV12 texture (optionally filled with `initial`, Y plane then UV plane, pitch
    /// `width`).
    pub fn create_nv12(
        &self,
        width: u32,
        height: u32,
        bind: D3D11_BIND_FLAG,
        initial: Option<&[u8]>,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let expected = (width as usize) * (height as usize) * 3 / 2;
        let data = initial
            .filter(|d| d.len() >= expected)
            .map(|d| D3D11_SUBRESOURCE_DATA {
                pSysMem: d.as_ptr().cast::<c_void>(),
                SysMemPitch: width,
                SysMemSlicePitch: 0,
            });
        let mut tex = None;
        // SAFETY: `desc` and `data` (whose buffer was checked to cover the NV12 surface) live
        // across the call; the out pointer is a valid local.
        unsafe {
            self.device.CreateTexture2D(
                &desc,
                data.as_ref().map(|d| d as *const _),
                Some(&mut tex),
            )?
        };
        tex.ok_or_else(windows::core::Error::empty)
    }

    pub fn flush(&self) {
        // SAFETY: valid immediate context.
        unsafe { self.context.Flush() };
    }

    /// A BGRA texture a capture thread writes frames into: the video processor reads it as
    /// input, and a copy or an upload writes it.
    pub fn create_bgra(&self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid device, descriptor and out pointer.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        tex.ok_or_else(Error::empty)
    }

    /// Records a copy of `src` into `dst`. Both must be on this device with the same size and
    /// format (`texture_size` and `texture_format` say).
    pub fn copy(&self, dst: &ID3D11Texture2D, src: &ID3D11Texture2D) -> Result<()> {
        let (d, s) = (texture_desc(dst), texture_desc(src));
        if (d.Width, d.Height, d.Format) != (s.Width, s.Height, s.Format) {
            return Err(Error::new(
                E_INVALIDARG,
                "copy between textures that differ",
            ));
        }
        // SAFETY: both textures are on this device with the same size and format, checked
        // above, which is what CopyResource requires.
        unsafe { self.context.CopyResource(dst, src) };
        Ok(())
    }

    /// Records a write of `pixels` (BGRA rows `pitch` bytes apart) into `area` of `dst`, a BGRA
    /// texture of this device with no CPU access.
    pub fn upload(
        &self,
        dst: &ID3D11Texture2D,
        area: (u32, u32, u32, u32),
        pixels: &[u8],
        pitch: usize,
    ) -> Result<()> {
        let (x, y, w, h) = area;
        let size = texture_size(dst);
        let fits = w > 0
            && h > 0
            && x.checked_add(w).is_some_and(|r| r <= size.0)
            && y.checked_add(h).is_some_and(|b| b <= size.1)
            && pitch >= (w as usize) * 4
            && pixels.len() >= pitch * (h as usize - 1) + (w as usize) * 4;
        if !fits || texture_desc(dst).Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(Error::new(
                E_INVALIDARG,
                "the pixels do not fit the texture",
            ));
        }
        let area = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + w,
            bottom: y + h,
            back: 1,
        };
        let pitch = u32::try_from(pitch).map_err(|_| Error::from(E_INVALIDARG))?;
        // SAFETY: the box is inside `dst` and `pixels` covers `h` rows of `w` BGRA pixels
        // `pitch` bytes apart (both checked above); the call copies them before it returns.
        unsafe {
            self.context.UpdateSubresource(
                dst,
                0,
                Some(&area),
                pixels.as_ptr().cast::<c_void>(),
                pitch,
                0,
            )
        };
        Ok(())
    }
}

fn texture_desc(tex: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid texture; `desc` is a valid out pointer.
    unsafe { tex.GetDesc(&mut desc) };
    desc
}

/// How long a region read waits for the GPU before it maps anyway.
const REGION_COPY_WAIT: Duration = Duration::from_millis(250);

/// Reads small BGRA regions of a texture back to the CPU (the part of a frame under the
/// pointer), through one staging texture that grows to the largest region asked for. The read
/// waits on a fence rather than inside `Map`, so the device lock is not held meanwhile.
pub struct RegionReadback {
    staging: Option<(ID3D11Texture2D, (u32, u32))>,
    fence: Option<Fence>,
    next_value: u64,
    event: Option<Event>,
}

impl RegionReadback {
    pub fn new(gpu: &Gpu) -> Self {
        Self {
            staging: None,
            fence: Fence::new(gpu).ok(),
            next_value: 1,
            event: Event::new().ok(),
        }
    }

    fn staging(&mut self, gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        if let Some((tex, size)) = &self.staging
            && size.0 >= w
            && size.1 >= h
        {
            return Ok(tex.clone());
        }
        let size = (
            self.staging.as_ref().map_or(w, |(_, s)| s.0.max(w)),
            self.staging.as_ref().map_or(h, |(_, s)| s.1.max(h)),
        );
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid device, descriptor and out pointer.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        let tex = tex.ok_or_else(Error::empty)?;
        self.staging = Some((tex.clone(), size));
        Ok(tex)
    }

    /// The pixels of `area` of `src` (a BGRA texture of this device), as rows of `w * 4`
    /// bytes with no padding. Waits for the GPU to reach the copy (at most 250 ms on the fence,
    /// then inside `Map`): call it on a capture thread, never on a stream executor.
    pub fn read(
        &mut self,
        gpu: &Gpu,
        src: &ID3D11Texture2D,
        area: (u32, u32, u32, u32),
    ) -> Result<Vec<u8>> {
        let (x, y, w, h) = area;
        let size = texture_size(src);
        let inside = w > 0
            && h > 0
            && x.checked_add(w).is_some_and(|r| r <= size.0)
            && y.checked_add(h).is_some_and(|b| b <= size.1);
        if !inside || texture_desc(src).Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(Error::new(E_INVALIDARG, "the region is not in the texture"));
        }
        let staging = self.staging(gpu, w, h)?;
        let src_box = D3D11_BOX {
            left: x,
            top: y,
            front: 0,
            right: x + w,
            bottom: y + h,
            back: 1,
        };
        // SAFETY: both textures are BGRA on this device; the box is inside `src` (checked
        // above) and the staging texture is at least `w` x `h`.
        unsafe {
            gpu.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, src, 0, Some(&src_box))
        };
        let value = self.next_value;
        self.next_value += 1;
        let signalled = self.fence.as_ref().is_some_and(|f| f.signal(value).is_ok());
        gpu.flush();
        if let (true, Some(fence), Some(event)) = (signalled, &self.fence, &self.event)
            && fence.completed() < value
            && fence.notify(value, event).is_ok()
        {
            let deadline = Instant::now() + REGION_COPY_WAIT;
            while fence.completed() < value {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || !wait_handle(event.raw(), left) {
                    break;
                }
            }
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: valid staging texture with CPU read access; `mapped` is a valid out pointer.
        unsafe {
            gpu.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?
        };
        let pitch = mapped.RowPitch as usize;
        let row = (w as usize) * 4;
        let mut out = vec![0u8; row * h as usize];
        if !mapped.pData.is_null() && pitch >= row {
            // SAFETY: Map succeeded, so pData points at the staging texture's rows, `RowPitch`
            // bytes apart, at least `h` of them with at least `w` BGRA pixels each (the texture
            // is at least `w` x `h`). The slice is used only before Unmap.
            let mapped_rows = unsafe {
                std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>(),
                    pitch * (h as usize - 1) + row,
                )
            };
            for (to, from) in out.chunks_exact_mut(row).zip(mapped_rows.chunks(pitch)) {
                to.copy_from_slice(&from[..row]);
            }
        }
        // SAFETY: balances the successful Map.
        unsafe { gpu.context.Unmap(&staging, 0) };
        if mapped.pData.is_null() || pitch < row {
            return Err(Error::new(
                E_FAIL,
                "the mapped region has an unexpected layout",
            ));
        }
        Ok(out)
    }
}

/// The WGC capture item for a monitor.
pub fn capture_item_for_monitor(hmonitor: usize) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    // SAFETY: `hmonitor` came from DXGI_OUTPUT_DESC in this process; the call validates it.
    unsafe { interop.CreateForMonitor(HMONITOR(hmonitor as *mut c_void)) }
}

/// The D3D11 texture behind a WGC frame's surface.
pub fn texture_from_surface(surface: &IDirect3DSurface) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
    // SAFETY: valid interop interface; returns an owned COM pointer of the requested type.
    unsafe { access.GetInterface() }
}

/// Width and height of a texture.
pub fn texture_size(tex: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: valid texture; `desc` is a valid out pointer.
    unsafe { tex.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// The convert fence (`GpuFence::D3d11Fence` in the design doc).
pub struct Fence {
    fence: ID3D11Fence,
    context: ID3D11DeviceContext4,
}

impl Fence {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        let device5: ID3D11Device5 = gpu.device.cast()?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: valid device; the out pointer is a valid local.
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)? };
        Ok(Self {
            fence: fence.ok_or_else(windows::core::Error::empty)?,
            context: gpu.context.cast()?,
        })
    }

    /// Queues a signal of `value` after the GPU work recorded so far.
    pub fn signal(&self, value: u64) -> Result<()> {
        // SAFETY: valid context and fence.
        unsafe { self.context.Signal(&self.fence, value) }
    }

    pub fn completed(&self) -> u64 {
        // SAFETY: valid fence.
        unsafe { self.fence.GetCompletedValue() }
    }

    /// Sets `event` when the fence reaches `value`.
    pub fn notify(&self, value: u64, event: &Event) -> Result<()> {
        // SAFETY: valid fence; the caller keeps `event` alive until it is signalled or the fence
        // is dropped.
        unsafe { self.fence.SetEventOnCompletion(value, event.raw()) }
    }

    /// Makes GPU work queued after this call wait until the fence reaches `value` (no CPU wait).
    pub fn gpu_wait(&self, value: u64) -> Result<()> {
        // SAFETY: valid context and fence.
        unsafe { self.context.Wait(&self.fence, value) }
    }
}

/// A two-row NV12 staging texture for reading the barcode strip back without stalling.
pub struct Readback {
    staging: ID3D11Texture2D,
    width: u32,
}

impl Readback {
    pub fn new(gpu: &Gpu, width: u32) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: 2,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid device, descriptor and out pointer.
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
        Ok(Self {
            staging: tex.ok_or_else(windows::core::Error::empty)?,
            width,
        })
    }

    /// Records a copy of two rows starting at even row `y` of `src` (an NV12 texture as wide).
    pub fn copy_rows(&self, gpu: &Gpu, src: &ID3D11Texture2D, y: u32) {
        let src_box = D3D11_BOX {
            left: 0,
            top: y & !1,
            front: 0,
            right: self.width,
            bottom: (y & !1) + 2,
            back: 1,
        };
        // SAFETY: both textures are NV12 of the same width on this device; the box is even
        // aligned and inside the source (the caller passes y + 2 <= source height).
        unsafe {
            gpu.context
                .CopySubresourceRegion(&self.staging, 0, 0, 0, 0, src, 0, Some(&src_box))
        };
    }

    /// The first luma row if the copy has finished, without waiting.
    pub fn try_read_row(&self, gpu: &Gpu) -> Result<Option<Vec<u8>>> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: valid staging texture; `mapped` is a valid out pointer.
        let r = unsafe {
            gpu.context.Map(
                &self.staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            )
        };
        match r {
            Ok(()) => {
                // SAFETY: Map succeeded, so pData points at the Y plane with at least `width`
                // readable bytes in row 0; the slice is copied before Unmap.
                let row = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>(), self.width as usize)
                }
                .to_vec();
                // SAFETY: balances the successful Map.
                unsafe { gpu.context.Unmap(&self.staging, 0) };
                Ok(Some(row))
            }
            Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The most staging textures a [`FrameReadbacks`] creates: one per frame in flight (a stream has
/// at most three) and one to spare.
const MAX_FRAME_READBACKS: usize = 4;

/// How long a read waits for the GPU to finish the copy before it maps anyway.
const FRAME_COPY_WAIT: Duration = Duration::from_secs(1);

/// Whole-frame readback for an encoder that takes its input in system memory: NV12 staging
/// textures of one size, each filled by a GPU copy of a converted frame and then mapped.
///
/// Per frame that is one GPU copy (texture to staging texture, recorded on the immediate context
/// after the convert that wrote the frame, so it runs after it) and one CPU copy out of the
/// mapped texture ([`FrameCopy::read_into`], 1.5 bytes per pixel: about 3 MB at 1920x1080).
pub struct FrameReadbacks {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    /// Staging textures no frame is in.
    free: Mutex<Vec<ID3D11Texture2D>>,
    made: AtomicUsize,
    /// Signalled after each copy, so the reading thread waits for the GPU without holding the
    /// device lock. `None` where the device has no fences: the read then waits inside `Map`.
    fence: Option<Fence>,
    next_value: AtomicU64,
    /// The reading thread's wait handle (one read at a time).
    event: Mutex<Option<Event>>,
}

impl FrameReadbacks {
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Arc<Self> {
        Arc::new(Self {
            device: gpu.device.clone(),
            context: gpu.context.clone(),
            width,
            height,
            free: Mutex::default(),
            made: AtomicUsize::new(0),
            fence: Fence::new(gpu).ok(),
            next_value: AtomicU64::new(1),
            event: Mutex::new(Event::new().ok()),
        })
    }

    fn staging(&self) -> Result<ID3D11Texture2D> {
        let free = self.free.lock().unwrap_or_else(|p| p.into_inner()).pop();
        if let Some(texture) = free {
            return Ok(texture);
        }
        if self.made.fetch_add(1, Ordering::AcqRel) >= MAX_FRAME_READBACKS {
            self.made.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::new(E_FAIL, "every readback texture is in use"));
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.width,
            Height: self.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid device, descriptor and out pointer.
        let made = unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) };
        match made.and_then(|()| tex.ok_or_else(Error::empty)) {
            Ok(texture) => Ok(texture),
            Err(e) => {
                self.made.fetch_sub(1, Ordering::AcqRel);
                Err(e)
            }
        }
    }

    /// Records a copy of `src` (an NV12 texture of this size on this device) into a staging
    /// texture and flushes, and returns at once: nothing here waits for the GPU. The copy is
    /// queued behind whatever was recorded for `src` before, so it reads the finished frame.
    pub fn copy(self: &Arc<Self>, src: &ID3D11Texture2D) -> Result<FrameCopy> {
        if !self.fits(src) {
            return Err(Error::new(
                E_INVALIDARG,
                "the frame is not NV12 at the encoder's size",
            ));
        }
        let staging = self.staging()?;
        // SAFETY: both textures are on this device, with the same size, format and one
        // subresource layout (checked above), which is what CopyResource requires.
        unsafe { self.context.CopyResource(&staging, src) };
        let value = self.fence.as_ref().and_then(|fence| {
            let value = self.next_value.fetch_add(1, Ordering::Relaxed);
            fence.signal(value).ok().map(|()| value)
        });
        // SAFETY: valid immediate context. Without the flush the copy could sit in the command
        // buffer until the next frame's convert.
        unsafe { self.context.Flush() };
        Ok(FrameCopy {
            pool: self.clone(),
            staging: Some(staging),
            value,
        })
    }

    /// Whether `src` can be copied: an NV12 texture of this size.
    pub fn fits(&self, src: &ID3D11Texture2D) -> bool {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture; `desc` is a valid out pointer.
        unsafe { src.GetDesc(&mut desc) };
        (desc.Width, desc.Height) == (self.width, self.height) && desc.Format == DXGI_FORMAT_NV12
    }

    /// Bytes of one packed frame.
    pub fn frame_len(&self) -> usize {
        nv12_len(self.width, self.height)
    }
}

/// One frame on its way to system memory. Dropping it gives the staging texture back.
pub struct FrameCopy {
    pool: Arc<FrameReadbacks>,
    staging: Option<ID3D11Texture2D>,
    /// The fence value that completes the copy, when the device has fences.
    value: Option<u64>,
}

impl FrameCopy {
    /// Waits for the copy, then packs the frame into `dst` (`frame_len` bytes: the luma plane and
    /// the chroma plane with no row padding). Blocks until the GPU has finished the frame: call
    /// it on a worker thread, never on a stream executor.
    pub fn read_into(&self, dst: &mut [u8]) -> Result<()> {
        let pool = &*self.pool;
        let staging = self.staging.as_ref().ok_or_else(Error::empty)?;
        // Wait on the fence first: `Map` would wait too, but holding the device lock, which the
        // executor needs to record the next convert.
        if let (Some(fence), Some(value)) = (&pool.fence, self.value) {
            let event = pool.event.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(event) = event.as_ref()
                && fence.completed() < value
                && fence.notify(value, event).is_ok()
            {
                // Bounded by a deadline that elapses whatever wakes the wait: a lost device
                // must not wedge the thread (`Map` then reports it).
                let deadline = Instant::now() + FRAME_COPY_WAIT;
                while fence.completed() < value {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() || !wait_handle(event.raw(), left) {
                        break;
                    }
                }
            }
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: valid staging texture with CPU read access; `mapped` is a valid out pointer.
        // Without the flag `Map` returns once the copy into the texture has finished.
        unsafe {
            pool.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?
        };
        let pitch = mapped.RowPitch as usize;
        let len = mapped_nv12_len(pitch, pool.width, pool.height);
        let packed = !mapped.pData.is_null() && pitch >= pool.width as usize && {
            // SAFETY: Map succeeded, so pData points at the mapped NV12 texture: `height` luma
            // rows and then `height / 2` chroma rows, `RowPitch` bytes apart and at least
            // `width` bytes long each, which is the `len` bytes read here. The slice is used
            // only before Unmap.
            let src = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), len) };
            pack_nv12(src, pitch, pool.width, pool.height, dst)
        };
        // SAFETY: balances the successful Map.
        unsafe { pool.context.Unmap(staging, 0) };
        if packed {
            Ok(())
        } else {
            Err(Error::new(
                E_FAIL,
                "the mapped frame has an unexpected layout",
            ))
        }
    }
}

impl Drop for FrameCopy {
    fn drop(&mut self) {
        if let Some(staging) = self.staging.take() {
            self.pool
                .free
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(staging);
        }
    }
}
