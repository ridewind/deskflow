use std::ptr;
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP,
    HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
};

pub enum CaptureStatus {
    Frame { width: u16, height: u16, maximized: bool },
    Minimized,
    NoChange,
}

pub enum CaptureError {
    WindowClosed,
    Other(String),
}

struct DxgiDuplicator {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    output_rect: RECT,
    has_first_frame: bool,
}

impl DxgiDuplicator {
    fn try_new_for_point(px: i32, py: i32) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;

            let mut adapter_idx = 0u32;
            while let Ok(adapter1) = factory.EnumAdapters1(adapter_idx) {
                adapter_idx += 1;
                let mut out_idx = 0u32;
                while let Ok(output) = adapter1.EnumOutputs(out_idx) {
                    out_idx += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    let r = desc.DesktopCoordinates;
                    if px >= r.left && px < r.right && py >= r.top && py < r.bottom {
                        let adapter: IDXGIAdapter = adapter1
                            .cast()
                            .map_err(|e| format!("adapter cast failed: {e}"))?;
                        let mut device: Option<ID3D11Device> = None;
                        let mut context: Option<ID3D11DeviceContext> = None;
                        D3D11CreateDevice(
                            &adapter,
                            D3D_DRIVER_TYPE_UNKNOWN,
                            None,
                            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                            None,
                            D3D11_SDK_VERSION,
                            Some(&mut device),
                            None,
                            Some(&mut context),
                        )
                        .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

                        let device = device.ok_or_else(|| "D3D11 device is None".to_string())?;
                        let context = context.ok_or_else(|| "D3D11 context is None".to_string())?;
                        let output1: IDXGIOutput1 = output
                            .cast()
                            .map_err(|e| format!("IDXGIOutput1 cast failed: {e}"))?;
                        let duplication = output1
                            .DuplicateOutput(&device)
                            .map_err(|e| format!("DuplicateOutput failed: {e}"))?;

                        let out_w = (r.right - r.left).max(1) as u32;
                        let out_h = (r.bottom - r.top).max(1) as u32;
                        let tex_desc = D3D11_TEXTURE2D_DESC {
                            Width: out_w,
                            Height: out_h,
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

                        let mut staging: Option<ID3D11Texture2D> = None;
                        device
                            .CreateTexture2D(&tex_desc, None, Some(&mut staging))
                            .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
                        let staging = staging.ok_or_else(|| "staging texture is None".to_string())?;

                        eprintln!(
                            "[sidecar-server] DXGI Desktop Duplication active on output rect=({},{}) {}x{}",
                            r.left, r.top, out_w, out_h
                        );

                        return Ok(Self {
                            _device: device,
                            context,
                            duplication,
                            staging,
                            output_rect: r,
                            has_first_frame: false,
                        });
                    }
                }
            }
        }
        Err("no DXGI output matched target window coordinates".to_string())
    }

    fn capture_region(
        &mut self,
        src_x: i32,
        src_y: i32,
        w: u32,
        h: u32,
        maximized: bool,
        out: &mut Vec<u8>,
    ) -> Result<CaptureStatus, String> {
        let out_w = (self.output_rect.right - self.output_rect.left).max(1) as u32;
        let out_h = (self.output_rect.bottom - self.output_rect.top).max(1) as u32;

        let rel_x = (src_x - self.output_rect.left).clamp(0, (out_w as i32) - 1) as u32;
        let rel_y = (src_y - self.output_rect.top).clamp(0, (out_h as i32) - 1) as u32;
        let copy_w = w.min(out_w.saturating_sub(rel_x)).max(1);
        let copy_h = h.min(out_h.saturating_sub(rel_y)).max(1);

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let timeout_ms = if self.has_first_frame { 16 } else { 100 };
            let acquire_res =
                self.duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource);

            if let Err(e) = acquire_res {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(CaptureStatus::NoChange);
                }
                return Err(format!("AcquireNextFrame failed: {e}"));
            }

            let tex_result: Result<(), String> = (|| {
                let res = resource.ok_or_else(|| "DXGI resource is None".to_string())?;
                let tex: ID3D11Texture2D = res
                    .cast()
                    .map_err(|e| format!("ID3D11Texture2D cast failed: {e}"))?;
                self.context.CopyResource(&self.staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("D3D11 Map failed: {e}"))?;

                let row_pitch = mapped.RowPitch as usize;
                let dst_stride = (copy_w as usize) * 4;
                out.resize(dst_stride * (copy_h as usize), 0);

                let src_base = mapped.pData as *const u8;
                for row in 0..(copy_h as usize) {
                    let src_off = ((rel_y as usize) + row) * row_pitch + (rel_x as usize) * 4;
                    let dst_off = row * dst_stride;
                    ptr::copy_nonoverlapping(
                        src_base.add(src_off),
                        out.as_mut_ptr().add(dst_off),
                        dst_stride,
                    );
                }

                self.context.Unmap(&self.staging, 0);
                Ok(())
            })();

            let _ = self.duplication.ReleaseFrame();
            tex_result?;
            self.has_first_frame = true;
            Ok(CaptureStatus::Frame {
                width: copy_w as u16,
                height: copy_h as u16,
                maximized,
            })
        }
    }
}

pub struct WindowCapturer {
    hwnd: HWND,
    fallback_x: i32,
    fallback_y: i32,
    width: u32,
    height: u32,
    dxgi: Option<DxgiDuplicator>,
    dxgi_disabled: bool,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    dib_bits: *mut u8,
}

impl WindowCapturer {
    pub fn new(hwnd_raw: u64, x: i32, y: i32, width: u32, height: u32) -> Result<Self, String> {
        let cx = x + (width as i32 / 2);
        let cy = y + (height as i32 / 2);
        let dxgi = match DxgiDuplicator::try_new_for_point(cx, cy) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("[sidecar-server] DXGI init unavailable ({e}), falling back to BitBlt");
                None
            }
        };

        let mut cap = Self {
            hwnd: HWND(hwnd_raw as *mut core::ffi::c_void),
            fallback_x: x,
            fallback_y: y,
            width: width.max(1),
            height: height.max(1),
            dxgi,
            dxgi_disabled: false,
            mem_dc: HDC::default(),
            bitmap: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            dib_bits: ptr::null_mut(),
        };
        if cap.dxgi.is_none() {
            cap.ensure_bitblt_surface(width.max(1), height.max(1))?;
        }
        Ok(cap)
    }

    fn release_bitblt_surface(&mut self) {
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
    }

    fn ensure_bitblt_surface(&mut self, width: u32, height: u32) -> Result<(), String> {
        if self.width == width && self.height == height && !self.dib_bits.is_null() {
            return Ok(());
        }
        self.release_bitblt_surface();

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

    pub fn capture_bgra(&mut self, out: &mut Vec<u8>) -> Result<CaptureStatus, CaptureError> {
        let mut src_x = self.fallback_x;
        let mut src_y = self.fallback_y;
        let mut w = self.width;
        let mut h = self.height;
        let mut maximized = false;

        unsafe {
            if !self.hwnd.is_invalid() {
                if !IsWindow(self.hwnd).as_bool() || !IsWindowVisible(self.hwnd).as_bool() {
                    return Err(CaptureError::WindowClosed);
                }
                if IsIconic(self.hwnd).as_bool() {
                    return Ok(CaptureStatus::Minimized);
                }
                maximized = IsZoomed(self.hwnd).as_bool();
                let mut rect = RECT::default();
                let got_rect = DwmGetWindowAttribute(
                    self.hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut rect as *mut RECT as *mut core::ffi::c_void,
                    std::mem::size_of::<RECT>() as u32,
                )
                .is_ok()
                    || GetWindowRect(self.hwnd, &mut rect).is_ok();
                if got_rect {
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

        if !self.dxgi_disabled {
            if let Some(dxgi) = self.dxgi.as_mut() {
                match dxgi.capture_region(src_x, src_y, w, h, maximized, out) {
                    Ok(status) => {
                        self.width = w;
                        self.height = h;
                        return Ok(status);
                    }
                    Err(e) => {
                        eprintln!("[sidecar-server] DXGI capture error ({e}), switching to BitBlt fallback");
                        self.dxgi = None;
                        self.dxgi_disabled = true;
                    }
                }
            }
        }

        self.ensure_bitblt_surface(w, h).map_err(CaptureError::Other)?;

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

        Ok(CaptureStatus::Frame {
            width: w as u16,
            height: h as u16,
            maximized,
        })
    }
}

impl Drop for WindowCapturer {
    fn drop(&mut self) {
        self.release_bitblt_surface();
    }
}
