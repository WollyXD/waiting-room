//! Captura no Windows (GDI): tela principal ou uma janela.

use super::{Frame, Sink};
use std::{ffi::c_void, ptr::null_mut};

type H = *mut c_void;

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bits: u16,
    compression: u32,
    image_size: u32,
    xppm: i32,
    yppm: i32,
    used: u32,
    important: u32,
    colors: [u32; 1],
}

#[repr(C)]
struct CursorInfo {
    size: u32,
    flags: u32,
    cursor: H,
    x: i32,
    y: i32,
}

#[link(name = "user32")]
extern "system" {
    fn GetDC(w: H) -> H;
    fn ReleaseDC(w: H, dc: H) -> i32;
    fn GetSystemMetrics(i: i32) -> i32;
    fn EnumWindows(cb: unsafe extern "system" fn(H, isize) -> i32, data: isize) -> i32;
    fn IsWindow(w: H) -> i32;
    fn IsWindowVisible(w: H) -> i32;
    fn IsIconic(w: H) -> i32;
    fn GetWindowTextW(w: H, text: *mut u16, max: i32) -> i32;
    fn GetWindowRect(w: H, r: *mut Rect) -> i32;
    fn PrintWindow(w: H, dc: H, flags: u32) -> i32;
    fn GetCursorInfo(info: *mut CursorInfo) -> i32;
    fn DrawIconEx(dc: H, x: i32, y: i32, icon: H, w: i32, h: i32, step: u32, brush: H, flags: u32) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateCompatibleDC(dc: H) -> H;
    fn CreateDIBSection(dc: H, info: *const BitmapInfo, usage: u32, bits: *mut *mut u8, section: H, offset: u32) -> H;
    fn SelectObject(dc: H, obj: H) -> H;
    fn DeleteObject(obj: H) -> i32;
    fn DeleteDC(dc: H) -> i32;
    fn SetStretchBltMode(dc: H, mode: i32) -> i32;
    fn StretchBlt(dst: H, x: i32, y: i32, w: i32, h: i32, src: H, sx: i32, sy: i32, sw: i32, sh: i32, rop: u32) -> i32;
}

fn title(w: H) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(w, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe extern "system" fn collect(w: H, data: isize) -> i32 {
    let list = &mut *(data as *mut Vec<(u64, String)>);
    if IsWindowVisible(w) != 0 && IsIconic(w) == 0 {
        let t = title(w);
        if !t.is_empty() && t != "Program Manager" && !t.starts_with("Waiting Room") {
            list.push((w as u64, t));
        }
    }
    1
}

/// 0 = tela inteira; o resto são janelas abertas.
pub fn sources() -> Vec<(u64, String)> {
    let mut list: Vec<(u64, String)> = vec![(0, "Desktop".into())];
    unsafe { EnumWindows(collect, &mut list as *mut _ as isize) };
    list.truncate(12);
    list
}

/// Bitmap em memória, BGRX, de cima para baixo.
struct Surface {
    dc: H,
    bitmap: H,
    old: H,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Surface {
    unsafe fn new(screen: H, w: i32, h: i32) -> Option<Surface> {
        let info = BitmapInfo {
            size: 40,
            width: w,
            height: -h,
            planes: 1,
            bits: 32,
            compression: 0,
            image_size: 0,
            xppm: 0,
            yppm: 0,
            used: 0,
            important: 0,
            colors: [0],
        };
        let dc = CreateCompatibleDC(screen);
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(screen, &info, 0, &mut bits, null_mut(), 0);
        if dc.is_null() || bitmap.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bitmap);
        Some(Surface { dc, bitmap, old, bits, w, h })
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

pub fn run(
    source: u64,
    sink: &Sink,
    ready: impl FnOnce(String) -> Result<(), String>,
) -> Result<(), String> {
    let window = source as usize as H;
    ready(if source == 0 { "Desktop".into() } else { title(window) })?;
    unsafe {
        let screen = GetDC(null_mut());
        let mut out: Option<Surface> = None;
        let mut full: Option<Surface> = None;
        let mut result = Ok(());
        let mut next = std::time::Instant::now();
        while !sink.stopped() {
            sink.pace(&mut next);
            if !sink.wants() {
                continue;
            }
            // tamanho da origem
            let (sw, sh) = if source == 0 {
                (GetSystemMetrics(0), GetSystemMetrics(1))
            } else {
                if IsWindow(window) == 0 {
                    break; // fechou a janela: fim do compartilhamento
                }
                let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
                if IsIconic(window) != 0 || GetWindowRect(window, &mut r) == 0 {
                    continue;
                }
                (r.right - r.left, r.bottom - r.top)
            };
            if sw <= 0 || sh <= 0 {
                continue;
            }
            let (tw, th) = sink.target_size(sw as u32, sh as u32);
            let (tw, th) = (tw as i32, th as i32);
            if !out.as_ref().is_some_and(|s| s.w == tw && s.h == th) {
                out = Surface::new(screen, tw, th);
            }
            let Some(dst) = &out else {
                result = Err("o Windows não criou a imagem de captura".to_string());
                break;
            };
            SetStretchBltMode(dst.dc, 4); // HALFTONE
            if source == 0 {
                StretchBlt(dst.dc, 0, 0, tw, th, screen, 0, 0, sw, sh, 0x00CC_0020);
                let mut c = CursorInfo { size: std::mem::size_of::<CursorInfo>() as u32, flags: 0, cursor: null_mut(), x: 0, y: 0 };
                if GetCursorInfo(&mut c) != 0 && c.flags & 1 != 0 {
                    let size = (32 * tw / sw).max(12);
                    DrawIconEx(dst.dc, c.x * tw / sw, c.y * th / sh, c.cursor, size, size, 0, null_mut(), 3);
                }
            } else {
                if !full.as_ref().is_some_and(|s| s.w == sw && s.h == sh) {
                    full = Surface::new(screen, sw, sh);
                }
                let Some(src) = &full else { continue };
                PrintWindow(window, src.dc, 2); // inclui conteúdo desenhado pela GPU
                StretchBlt(dst.dc, 0, 0, tw, th, src.dc, 0, 0, sw, sh, 0x00CC_0020);
            }
            let bgrx = std::slice::from_raw_parts(dst.bits, (tw * th * 4) as usize);
            let mut rgb = Vec::with_capacity((tw * th * 3) as usize);
            for p in bgrx.chunks_exact(4) {
                rgb.extend_from_slice(&[p[2], p[1], p[0]]);
            }
            sink.push(Frame { w: tw as u32, h: th as u32, rgb });
        }
        ReleaseDC(null_mut(), screen);
        result
    }
}
