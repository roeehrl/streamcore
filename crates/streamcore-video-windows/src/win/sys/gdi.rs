//! A display copied with GDI: `BitBlt` (`SRCCOPY`) from the screen's device context into a
//! top-down 32-bit DIB section, and the pointer drawn into the copy with `DrawIconEx`. It works on
//! any display driver (a display-only driver, a virtual machine's basic display, a remote
//! session), at the CPU's cost.
//!
//! Without `CAPTUREBLT`: the desktop is composed by DWM (always, from Windows 8), and the screen's
//! device context reads the composed image, layered windows included, so the flag adds nothing
//! here, while it is known to make the pointer flicker, which a copy at every poll would show.
//!
//! Coordinates are physical desktop pixels: the calling thread must be per-monitor DPI aware
//! (`d3d::PhysicalPixels`) while it creates and uses a [`ScreenCopy`]. A `ScreenCopy` holds GDI
//! handles of the thread that made it and is not `Send`.

use std::ffi::c_void;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HICON, ICONINFO,
};
use windows::core::Error;

/// `E_FAIL`, for a GDI call that failed without setting an error of its own.
const E_FAIL: u32 = 0x8000_4005;

fn code(e: &Error) -> u32 {
    match e.code().0 as u32 {
        0 => E_FAIL,
        c => c,
    }
}

/// A screen rectangle copied into memory.
pub struct ScreenCopy {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut u8,
    /// `[left, top, right, bottom]` in physical desktop pixels.
    rect: [i32; 4],
}

impl ScreenCopy {
    /// A copy of `rect` (`[left, top, right, bottom]`, physical desktop pixels). The error is an
    /// `HRESULT`.
    pub fn new(rect: [i32; 4]) -> Result<Self, u32> {
        let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
        if w <= 0 || h <= 0 {
            return Err(E_FAIL);
        }
        // SAFETY: the screen's device context; released in Drop (or below on failure).
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return Err(E_FAIL);
        }
        // SAFETY: a memory context compatible with the screen's; deleted in Drop.
        let memory = unsafe { CreateCompatibleDC(Some(screen)) };
        if memory.is_invalid() {
            // SAFETY: releases the context taken above, once.
            unsafe { ReleaseDC(None, screen) };
            return Err(E_FAIL);
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // Negative: rows top-down, as a texture's.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: `info` describes a 32-bit top-down bitmap and lives across the call; `bits`
        // is a live out pointer that receives the bitmap's memory, owned by the bitmap.
        let bitmap =
            unsafe { CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0) };
        let bitmap = match bitmap {
            Ok(b) if !bits.is_null() => b,
            other => {
                let failure = other.err().map_or(E_FAIL, |e| code(&e));
                // SAFETY: deletes and releases the contexts made above, once each.
                unsafe {
                    let _ = DeleteDC(memory);
                    ReleaseDC(None, screen);
                }
                return Err(failure);
            }
        };
        // SAFETY: selects the bitmap into the memory context; the previous object is selected
        // back in Drop before either is deleted.
        let previous = unsafe { SelectObject(memory, bitmap.into()) };
        Ok(Self {
            screen,
            memory,
            bitmap,
            previous,
            bits: bits.cast(),
            rect,
        })
    }

    /// The rectangle this copies.
    pub fn rect(&self) -> [i32; 4] {
        self.rect
    }

    pub fn size(&self) -> (u32, u32) {
        (
            (self.rect[2] - self.rect[0]) as u32,
            (self.rect[3] - self.rect[1]) as u32,
        )
    }

    /// Copies the screen now, with the pointer drawn in when `cursor` and it is shown, and
    /// returns the pixels: BGRA rows of `size().0 * 4` bytes, top row first, alpha undefined.
    /// The error is an `HRESULT` (from `GetLastError`: access denied while the secure desktop
    /// is up, for one).
    pub fn copy(&mut self, cursor: bool) -> Result<&mut [u8], u32> {
        let (w, h) = self.size();
        // SAFETY: both contexts are live; the rectangle is inside the bitmap selected into the
        // memory context, and the screen context reads any desktop rectangle.
        unsafe {
            BitBlt(
                self.memory,
                0,
                0,
                w as i32,
                h as i32,
                Some(self.screen),
                self.rect[0],
                self.rect[1],
                SRCCOPY,
            )
        }
        .map_err(|e| code(&e))?;
        if cursor {
            self.draw_cursor();
        }
        // SAFETY: completes GDI's queued drawing into the bitmap before its memory is read.
        let _ = unsafe { GdiFlush() };
        let len = (w as usize) * (h as usize) * 4;
        // SAFETY: `bits` is the DIB section's memory: `h` rows of `w` 32-bit pixels with no
        // padding (32-bit rows are always DWORD-aligned), alive as long as the bitmap, which
        // lives as long as `self`; the slice borrows `self` mutably, so nothing else touches it.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.bits, len) })
    }

    /// Draws the pointer, if it is shown, where it is on the screen.
    fn draw_cursor(&self) {
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..CURSORINFO::default()
        };
        // SAFETY: `info` is a live CURSORINFO with cbSize set.
        if unsafe { GetCursorInfo(&mut info) }.is_err()
            || info.flags.0 & CURSOR_SHOWING.0 == 0
            || info.hCursor.is_invalid()
        {
            return;
        }
        let icon = HICON(info.hCursor.0);
        let mut icon_info = ICONINFO::default();
        // SAFETY: a live out struct; the bitmaps it returns are deleted below.
        if unsafe { GetIconInfo(icon, &mut icon_info) }.is_err() {
            return;
        }
        // SAFETY: GetIconInfo made these bitmaps for the caller to delete; a null one is
        // skipped.
        unsafe {
            if !icon_info.hbmMask.is_invalid() {
                let _ = DeleteObject(icon_info.hbmMask.into());
            }
            if !icon_info.hbmColor.is_invalid() {
                let _ = DeleteObject(icon_info.hbmColor.into());
            }
        }
        let at = POINT {
            x: info.ptScreenPos.x - icon_info.xHotspot as i32 - self.rect[0],
            y: info.ptScreenPos.y - icon_info.yHotspot as i32 - self.rect[1],
        };
        // SAFETY: draws the system's current cursor into the live memory context, at its
        // natural size; GDI clips what falls outside the bitmap.
        let _ = unsafe { DrawIconEx(self.memory, at.x, at.y, icon, 0, 0, 0, None, DI_NORMAL) };
    }
}

impl Drop for ScreenCopy {
    fn drop(&mut self) {
        // SAFETY: puts back the object the context had, then deletes the bitmap and the memory
        // context and releases the screen's context, each once, on the thread that made them.
        unsafe {
            SelectObject(self.memory, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.memory);
            ReleaseDC(None::<HWND>, self.screen);
        }
    }
}
