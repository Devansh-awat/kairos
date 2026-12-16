//! A picture of the window in front, for frames, through PrintWindow: the window draws itself into our bitmap, so no
//! capture session starts and Windows shows no border around it. PW_RENDERFULLCONTENT takes what DirectComposition and
//! GPU windows draw too (Krita's canvas, WinUI apps), PW_CLIENTONLY leaves out the title bar.

use std::ptr::null_mut;
use std::time::Duration;

use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC, ScreenToClient, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows_sys::Win32::Storage::Xps::{PrintWindow, PW_CLIENTONLY};
use windows_sys::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, PW_RENDERFULLCONTENT};

use crate::frames::{shrink, Image, Spot};

const MAX_SIDE: i32 = 16384;

/// kairosd isn't DPI aware, so on a scaled display Windows would give it the window's size scaled down while
/// PrintWindow draws at full size, and the picture would lose its right and bottom. This makes the thread see real
/// pixels until dropped.
struct Aware(DPI_AWARENESS_CONTEXT);

impl Aware {
    fn new() -> Aware {
        // SAFETY: only changes how this thread's Win32 calls scale sizes; the old setting comes back on drop.
        Aware(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for Aware {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: puts back what `new` replaced.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

/// `window` of `pid` when it is the window in front and not minimized.
unsafe fn in_front(window: u64, pid: u32) -> Option<HWND> {
    let hwnd = window as usize as HWND;
    if hwnd.is_null() || GetForegroundWindow() != hwnd || IsIconic(hwnd) != 0 {
        return None;
    }
    let mut owner = 0u32;
    GetWindowThreadProcessId(hwnd, &mut owner);
    (owner == pid).then_some(hwnd)
}

/// Often enough to see most clicks.
pub fn pointer_every(_backend: &str) -> Option<Duration> {
    Some(Duration::from_millis(100))
}

/// Where the pointer is over the window `window` of process `pid`, None when that window isn't the one in front. A
/// button counts as down when it is, or went down since the last look.
pub fn pointer(_backend: &str, window: u64, pid: u32) -> Option<Spot> {
    let _aware = Aware::new();
    // SAFETY: plain Win32 calls on a window handle, which Windows checks.
    unsafe {
        let hwnd = in_front(window, pid)?;
        let mut r: RECT = std::mem::zeroed();
        let mut p: POINT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut r) == 0 || GetCursorPos(&mut p) == 0 || ScreenToClient(hwnd, &mut p) == 0 {
            return None;
        }
        let down = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].into_iter().any(|k| GetAsyncKeyState(i32::from(k)) as u16 & 0x8001 != 0);
        Some(Spot { x: f64::from(p.x), y: f64::from(p.y), w: f64::from(r.right - r.left), h: f64::from(r.bottom - r.top), down: Some(down) })
    }
}

/// The window `window` of process `pid` if it is still the one in front, None when another one is.
pub fn capture(_backend: &str, window: u64, pid: u32) -> Result<Option<Image>> {
    let _aware = Aware::new();
    // SAFETY: plain Win32 calls on a window handle, which Windows checks; every GDI object made here is freed below.
    unsafe {
        let Some(hwnd) = in_front(window, pid) else { return Ok(None) };
        let mut r: RECT = std::mem::zeroed();
        if GetClientRect(hwnd, &mut r) == 0 {
            return Ok(None);
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
            return Ok(None);
        }
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        let result = if bitmap.is_null() || bits.is_null() {
            Err(anyhow::anyhow!("could not make a bitmap of {w}x{h}"))
        } else {
            let old = SelectObject(dc, bitmap);
            let printed = PrintWindow(hwnd, dc, PW_CLIENTONLY | PW_RENDERFULLCONTENT) != 0;
            GdiFlush();
            let img = printed.then(|| {
                let px = std::slice::from_raw_parts(bits as *const u8, w as usize * h as usize * 4);
                shrink(px, w as u32, h as u32, w as usize * 4, true)
            });
            SelectObject(dc, old);
            Ok(img)
        };
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        match result? {
            Some(img) => Ok(Some(img)),
            None => bail!("PrintWindow failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Run on a real Windows desktop: `kairosd-test.exe --ignored --nocapture windows_capture`, with the window to take
    // in front within 5 seconds. KAIROS_FRAME_OUT=<file.jpg> keeps the picture.
    #[test]
    #[ignore = "needs a Windows desktop with a window in front"]
    fn windows_capture_takes_the_window_in_front_and_nothing_else() {
        std::thread::sleep(std::time::Duration::from_secs(5));
        let hwnd = unsafe { GetForegroundWindow() };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        let started = std::time::Instant::now();
        let img = capture("GetForegroundWindow", hwnd as usize as u64, pid).unwrap().expect("the window in front");
        println!("{}x{} in {:?}", img.w, img.h, started.elapsed());
        assert!(img.rgb.iter().any(|&v| v != 0), "all black");
        assert_eq!(capture("GetForegroundWindow", hwnd as usize as u64, pid + 1).unwrap(), None);
        if let Ok(out) = std::env::var("KAIROS_FRAME_OUT") {
            let mut jpg = Vec::new();
            jpeg_encoder::Encoder::new(&mut jpg, 70).encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
            std::fs::write(out, jpg).unwrap();
        }
    }
}
