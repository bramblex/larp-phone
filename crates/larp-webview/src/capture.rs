use std::ffi::c_void;
use std::ptr;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, ClientToScreen, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HALFTONE,
    HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode, StretchBlt,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetClientRect, GetWindowLongW, GetWindowRect, HWND_BOTTOM, IsIconic,
    IsWindowVisible, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SetLayeredWindowAttributes,
    SetWindowLongW, SetWindowPos, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

#[link(name = "user32")]
unsafe extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, flags: u32) -> i32;
}

/// Pluggable frame capture interface (Phase 1: `PrintWindowBackend`; Phase 2: WGC / CompositionController).
pub trait FrameCaptureBackend: Send {
    /// Captures a `width * height * 4` top-down BGRA8 frame into `dst_bgra`.
    fn capture_bgra(&mut self, dst_bgra: &mut [u8]) -> bool;
}

/// Enables Per-Monitor V2 DPI awareness so hidden `512×1024` windows render at exact physical pixels.
pub fn enable_per_monitor_dpi() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Converts a borderless window into an unobtrusive hidden streaming ToolWindow:
/// - `WS_EX_TOOLWINDOW`: omitted from Taskbar and Alt+Tab
/// - `WS_EX_NOACTIVATE`: never steals focus from GTA VI
/// - `WS_EX_TRANSPARENT`: 100% click-through
/// - `WS_EX_LAYERED` + `LWA_ALPHA = 1` + `HWND_BOTTOM`: invisible behind all desktop windows while
///   remaining inside the primary monitor rect so Windows 11 DWM & WebView2 always composite live frames.
pub fn configure_hidden_tool_window(hwnd_raw: isize, width: u32, height: u32) {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        let cur = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let next = (cur & !WS_EX_APPWINDOW.0)
            | WS_EX_TOOLWINDOW.0
            | WS_EX_NOACTIVATE.0
            | WS_EX_TRANSPARENT.0
            | WS_EX_LAYERED.0;
        let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, next as i32);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);

        let _ = SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            width as i32,
            height as i32,
            SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// Phase 1 capture backend using Win32 `PrintWindow(PW_RENDERFULLCONTENT)` with strict client-area cropping.
pub struct PrintWindowBackend {
    hwnd: HWND,
    width: u32,
    height: u32,
    screen_dc: HDC,
    dst_dc: HDC,
    dst_bmp: HBITMAP,
    bits_ptr: *mut c_void,
    src_dc: HDC,
    src_bmp: Option<HBITMAP>,
    src_w: i32,
    src_h: i32,
}

unsafe impl Send for PrintWindowBackend {}

impl PrintWindowBackend {
    pub fn new(hwnd_raw: isize, width: u32, height: u32) -> Option<Self> {
        let hwnd = HWND(hwnd_raw as *mut c_void);
        unsafe {
            let screen_dc = GetDC(None);
            let dst_dc = CreateCompatibleDC(Some(screen_dc));
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down BGRA8 DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits_ptr: *mut c_void = ptr::null_mut();
            let Ok(dst_bmp) = CreateDIBSection(Some(dst_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) else {
                let _ = DeleteDC(dst_dc);
                ReleaseDC(None, screen_dc);
                return None;
            };
            if bits_ptr.is_null() {
                let _ = DeleteObject(HGDIOBJ(dst_bmp.0));
                let _ = DeleteDC(dst_dc);
                ReleaseDC(None, screen_dc);
                return None;
            }
            SelectObject(dst_dc, HGDIOBJ(dst_bmp.0));
            SetStretchBltMode(dst_dc, HALFTONE);
            let src_dc = CreateCompatibleDC(Some(screen_dc));

            Some(Self {
                hwnd,
                width,
                height,
                screen_dc,
                dst_dc,
                dst_bmp,
                bits_ptr,
                src_dc,
                src_bmp: None,
                src_w: 0,
                src_h: 0,
            })
        }
    }
}

impl FrameCaptureBackend for PrintWindowBackend {
    fn capture_bgra(&mut self, dst_bgra: &mut [u8]) -> bool {
        let expected = (self.width as usize) * (self.height as usize) * 4;
        if dst_bgra.len() != expected {
            return false;
        }
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                return false;
            }
            let mut rect = RECT::default();
            if GetWindowRect(self.hwnd, &mut rect).is_err() {
                return false;
            }
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 32 || h <= 32 {
                return false;
            }
            if w != self.src_w || h != self.src_h {
                if let Some(old) = self.src_bmp.take() {
                    let _ = DeleteObject(HGDIOBJ(old.0));
                }
                let bmp = CreateCompatibleBitmap(self.screen_dc, w, h);
                SelectObject(self.src_dc, HGDIOBJ(bmp.0));
                self.src_bmp = Some(bmp);
                self.src_w = w;
                self.src_h = h;
            }
            if PrintWindow(self.hwnd, self.src_dc, PW_RENDERFULLCONTENT) == 0 {
                return false;
            }

            let mut crop_x = 0i32;
            let mut crop_y = 0i32;
            let mut crop_w = self.src_w;
            let mut crop_h = self.src_h;
            let mut client_rect = RECT::default();
            if GetClientRect(self.hwnd, &mut client_rect).is_ok() {
                let mut origin = POINT { x: 0, y: 0 };
                if ClientToScreen(self.hwnd, &mut origin).as_bool() {
                    let cw = client_rect.right - client_rect.left;
                    let ch = client_rect.bottom - client_rect.top;
                    let ox = (origin.x - rect.left).max(0);
                    let oy = (origin.y - rect.top).max(0);
                    if cw > 32 && ch > 32 && ox + cw <= self.src_w && oy + ch <= self.src_h {
                        crop_x = ox;
                        crop_y = oy;
                        crop_w = cw;
                        crop_h = ch;
                    }
                }
            }

            let _ = StretchBlt(
                self.dst_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(self.src_dc),
                crop_x,
                crop_y,
                crop_w,
                crop_h,
                SRCCOPY,
            );
            ptr::copy_nonoverlapping(self.bits_ptr.cast::<u8>(), dst_bgra.as_mut_ptr(), expected);
            true
        }
    }
}

impl Drop for PrintWindowBackend {
    fn drop(&mut self) {
        unsafe {
            if let Some(old) = self.src_bmp.take() {
                let _ = DeleteObject(HGDIOBJ(old.0));
            }
            let _ = DeleteObject(HGDIOBJ(self.dst_bmp.0));
            let _ = DeleteDC(self.src_dc);
            let _ = DeleteDC(self.dst_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

/// Fast BGRA8 chroma-key / alpha overlay compositor for rendering transient WebView2 OS overlays
/// (Toast / Hold-Exit progress bar) onto an active App frame without software UI drawing dependencies.
/// Pixels matching the transparent sentinel key `(B=255, G=0, R=255)` or `alpha == 0` are skipped.
pub fn composite_overlay_bgra(dst_bgra: &mut [u8], overlay_bgra: &[u8]) {
    if dst_bgra.len() != overlay_bgra.len() {
        return;
    }
    for (d, s) in dst_bgra.chunks_exact_mut(4).zip(overlay_bgra.chunks_exact(4)) {
        // Chroma-key transparent sentinel `#ff00ff` (BGRA: 255, 0, 255) — PrintWindow sets alpha=255 on GDI DIBs
        if s[0] >= 245 && s[1] <= 12 && s[2] >= 245 {
            continue;
        }
        let a = s[3] as u32;
        if a == 0 {
            continue;
        }
        if a == 255 {
            d[0] = s[0];
            d[1] = s[1];
            d[2] = s[2];
            d[3] = 255;
        } else {
            let inv = 255 - a;
            d[0] = ((s[0] as u32 * a + d[0] as u32 * inv) / 255) as u8;
            d[1] = ((s[1] as u32 * a + d[1] as u32 * inv) / 255) as u8;
            d[2] = ((s[2] as u32 * a + d[2] as u32 * inv) / 255) as u8;
            d[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_composite_skips_chroma_key_and_blends_visible_pixels() {
        let mut dst = vec![10, 20, 30, 255, 40, 50, 60, 255];
        // Pixel 0: chroma-key #ff00ff -> skipped; Pixel 1: opaque blue -> overwrites
        let overlay = vec![255, 0, 255, 255, 200, 100, 50, 255];
        composite_overlay_bgra(&mut dst, &overlay);
        assert_eq!(&dst[0..4], &[10, 20, 30, 255]);
        assert_eq!(&dst[4..8], &[200, 100, 50, 255]);
    }
}
