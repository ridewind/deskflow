use std::ptr;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP,
    HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsWindow, IsWindowVisible};

pub enum CaptureError {
    WindowClosed,
    Other(String),
}

pub struct WindowCapturer {
    hwnd: HWND,
    fallback_x: i32,
    fallback_y: i32,
    width: u32,
    height: u32,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    dib_bits: *mut u8,
}

impl WindowCapturer {
    pub fn new(hwnd_raw: u64, x: i32, y: i32, width: u32, height: u32) -> Result<Self, String> {
        let mut cap = Self {
            hwnd: HWND(hwnd_raw as *mut core::ffi::c_void),
            fallback_x: x,
            fallback_y: y,
            width: 0,
            height: 0,
            mem_dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            dib_bits: ptr::null_mut(),
        };
        cap.ensure_surface(width.max(1), height.max(1))?;
        Ok(cap)
    }

    fn release_surface(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                    self.old_obj = HGDIOBJ::default();
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap);
                    self.bitmap = HBITMAP::default();
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
        }
        self.dib_bits = ptr::null_mut();
        self.width = 0;
        self.height = 0;
    }

    fn ensure_surface(&mut self, width: u32, height: u32) -> Result<(), String> {
        if self.width == width && self.height == height && !self.dib_bits.is_null() {
            return Ok(());
        }
        self.release_surface();

        unsafe {
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err("GetDC(nullptr) failed".to_string());
            }

            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return Err("CreateCompatibleDC failed".to_string());
            }

            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down BGRA32
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };

            let mut bits: *mut core::ffi::c_void = ptr::null_mut();
            let bitmap = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(HWND::default(), screen_dc);
                    format!("CreateDIBSection failed: {e}")
                })?;

            let old_obj = SelectObject(mem_dc, bitmap);
            let _ = ReleaseDC(HWND::default(), screen_dc);

            self.mem_dc = mem_dc;
            self.bitmap = bitmap;
            self.old_obj = old_obj;
            self.dib_bits = bits as *mut u8;
            self.width = width;
            self.height = height;
        }
        Ok(())
    }

    /// Captures the DWM-composited region on the virtual monitor where the target window lives.
    /// Detects window closure/hide so the Linux proxy window closes immediately.
    pub fn capture_bgra(&mut self, out: &mut Vec<u8>) -> Result<(u16, u16), CaptureError> {
        let mut src_x = self.fallback_x;
        let mut src_y = self.fallback_y;
        let mut w = self.width;
        let mut h = self.height;

        unsafe {
            if !self.hwnd.is_invalid() {
                if !IsWindow(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() {
                    return Err(CaptureError::WindowClosed);
                }
                let mut rect = RECT::default();
                if GetWindowRect(self.hwnd, &mut rect).is_ok() {
                    let rw = (rect.right - rect.left).max(1) as u32;
                    let rh = (rect.bottom - rect.top).max(1) as u32;
                    if rw <= 7680 && rh <= 4320 {
                        src_x = rect.left;
                        src_y = rect.top;
                        w = rw;
                        h = rh;
                    }
                }
            }
        }

        self.ensure_surface(w, h).map_err(CaptureError::Other)?;

        unsafe {
            let screen_dc = GetDC(HWND::default());
            if screen_dc.is_invalid() {
                return Err(CaptureError::Other("GetDC(nullptr) failed during capture".to_string()));
            }
            let res = BitBlt(
                self.mem_dc,
                0,
                0,
                w as i32,
                h as i32,
                screen_dc,
                src_x,
                src_y,
                SRCCOPY | CAPTUREBLT,
            );
            let _ = ReleaseDC(HWND::default(), screen_dc);
            if let Err(e) = res {
                return Err(CaptureError::Other(format!("BitBlt failed: {e}")));
            }

            let byte_len = (w as usize) * (h as usize) * 4;
            out.resize(byte_len, 0);
            ptr::copy_nonoverlapping(self.dib_bits, out.as_mut_ptr(), byte_len);
        }

        Ok((w as u16, h as u16))
    }
}

impl Drop for WindowCapturer {
    fn drop(&mut self) {
        self.release_surface();
    }
}
