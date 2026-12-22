//! For tests: a real window whose controls are looked at as they are on the screen. `PrintWindow`
//! has a window paint afresh, which hides what an earlier paint failed to cover; this reads the
//! pixels that are there.
//!
//! The window is one nobody sees or clicks: shown (a hidden window has no surface), but fully
//! transparent, and never active.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetWindowDC, HGDIOBJ, InvalidateRect, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    ReleaseDC, SRCCOPY, SelectObject, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowRect, LWA_ALPHA, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, ShowWindow, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

use super::{controls, paint, theme};

/// What [`Host::scribble`] leaves (`0x00BBGGRR`): a colour nothing of the viewer's has.
pub const SCRIBBLE: u32 = 0x00_ff_00_ff;

pub struct Host(pub HWND);

extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match theme::message(msg, wp, lp) {
        Some(r) => r,
        None => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// The pixels of a control, frame included.
#[derive(PartialEq, Eq)]
pub struct Pixels {
    pub width: usize,
    /// `0x00BBGGRR`, rows from the top.
    pub at: Vec<u32>,
}

impl Pixels {
    /// How many are of colour `c`.
    pub fn count(&self, c: u32) -> usize {
        self.at.iter().filter(|p| **p == c).count()
    }

    /// The columns with colour `c` in them, from the left.
    pub fn columns(&self, c: u32) -> Vec<usize> {
        (0..self.width).filter(|x| self.at.iter().skip(*x).step_by(self.width).any(|p| *p == c)).collect()
    }

    /// The rows with colour `c` in them, from the top.
    pub fn rows(&self, c: u32) -> Vec<usize> {
        self.at.chunks(self.width).enumerate().filter(|(_, row)| row.contains(&c)).map(|(y, _)| y).collect()
    }
}

impl Host {
    /// A window `w` by `h` pixels.
    pub fn new(w: i32, h: i32) -> Self {
        controls::init_common_controls();
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: instance.into(),
                lpszClassName: w!("iv-test-surface"),
                hbrBackground: theme::window_brush(),
                ..Default::default()
            };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                w!("iv-test-surface"),
                w!(""),
                WS_POPUP,
                0,
                0,
                w,
                h,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("host window");
            SetLayeredWindowAttributes(hwnd, Default::default(), 0, LWA_ALPHA).expect("transparent");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Self(hwnd)
        }
    }

    /// Lets the windows of this thread paint what they have asked to.
    pub fn settle(&self) {
        unsafe {
            let _ = UpdateWindow(self.0);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }

    /// Repaints all of `control`, frame included, as nothing in the program does on its own.
    pub fn repaint(&self, control: HWND) {
        unsafe {
            let _ = RedrawWindow(Some(control), None, None, RDW_FRAME | RDW_INVALIDATE | RDW_UPDATENOW);
        }
    }

    /// Covers all of `control` in [`SCRIBBLE`], frame included, behind its back.
    pub fn scribble(&self, control: HWND) {
        let (w, h) = size(control);
        unsafe {
            let dc = GetWindowDC(Some(control));
            paint::fill(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, SCRIBBLE);
            ReleaseDC(Some(control), dc);
        }
    }

    /// Asks for one pixel of `control` to be painted, and lets it paint.
    pub fn touch(&self, control: HWND) {
        unsafe {
            let _ = InvalidateRect(Some(control), Some(&RECT { left: 0, top: 0, right: 1, bottom: 1 }), false);
        }
        self.settle();
    }

    /// What is on `control`'s surface.
    pub fn read(&self, control: HWND) -> Pixels {
        let (w, h) = size(control);
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let window = GetWindowDC(Some(control));
            let memory = CreateCompatibleDC(Some(window));
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0).expect("bitmap");
            let old = SelectObject(memory, HGDIOBJ(bitmap.0));
            BitBlt(memory, 0, 0, w, h, Some(window), 0, 0, SRCCOPY).expect("read the surface");
            let at = std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize)
                .iter()
                // a bitmap's `0x00RRGGBB`
                .map(|p| (p & 0xff) << 16 | (p & 0xff00) | (p >> 16 & 0xff))
                .collect();
            SelectObject(memory, old);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(memory);
            ReleaseDC(Some(control), window);
            Pixels { width: w as usize, at }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn size(control: HWND) -> (i32, i32) {
    let mut r = RECT::default();
    unsafe { GetWindowRect(control, &mut r) }.expect("window rectangle");
    (r.right - r.left, r.bottom - r.top)
}
