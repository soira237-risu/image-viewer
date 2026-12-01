//! HDR output: showing the highlights of float images on a monitor in HDR mode.
//!
//! The window normally shows its frame through GDI, which carries 8-bit sRGB and stays at SDR
//! white on an HDR monitor. Brighter light needs a DXGI swap chain in scRGB (linear half floats),
//! and a swap chain needs a Direct3D device, which loads the graphics driver (100+ MB of memory
//! on its own). So the device exists only while it shows something GDI cannot: a picture with
//! highlights ([`crate::raster::Picture::has_gain`]) on a monitor in HDR mode. Then the frame,
//! still drawn on the CPU, is copied into a swap chain composed over the window
//! (DirectComposition); otherwise the device is released and GDI paints again.
//!
//! Whether a monitor is in HDR mode and its SDR white level come from the display configuration
//! (user32, no driver); its peak brightness from DXGI's description of the output, read only
//! when a picture with highlights is about to be shown on it. The graphics DLLs themselves
//! (dxgi, d3d11, dcomp) are loaded only then too ([`system`]), not with every start.

use std::time::Instant;

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{IDCompositionDevice, IDCompositionTarget, IDCompositionVisual};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory1, IDXGIFactory2, IDXGIOutput6, IDXGISwapChain1,
    IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
};
use windows::core::Interface;

use crate::raster::{Frame, HdrTarget};

/// Rows of the frame converted and copied to the swap chain at a time, through two CPU-writable
/// textures of this height used in turn (1.3 MB each at 2560 pixels wide). Measured on an AMD
/// driver at 2560×1600: frame-sized upload textures and `UpdateSubresource` grew the process by
/// 130 to 190 MB, which the driver kept after the device was released (and, for textures,
/// again with every new device); two small strips cost about 30 MB.
const STRIP_ROWS: usize = 64;

/// Peak brightness assumed for an HDR monitor that does not report one.
const UNKNOWN_PEAK_NITS: f32 = 1000.0;
/// Below this headroom (peak over SDR white) the monitor shows highlights no brighter than GDI
/// does, and the swap chain is not worth its memory.
const MIN_HEADROOM: f32 = 1.1;

/// What a monitor in HDR mode reports about itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HdrMonitor {
    /// Luminance of SDR white (the "SDR content brightness" setting), in nits.
    pub sdr_white_nits: f32,
    /// The brightest it shows, in nits.
    pub peak_nits: f32,
}

impl HdrMonitor {
    /// How the frame is drawn for it, `None` when it has no room above SDR white.
    pub fn target(&self) -> Option<HdrTarget> {
        let headroom = self.peak_nits / self.sdr_white_nits;
        (headroom >= MIN_HEADROOM).then_some(HdrTarget { headroom, sdr_white: self.sdr_white_nits / 80.0 })
    }
}

/// HDR output of the main window: the monitor it was last looked up for, what that monitor
/// shows, and the swap chain while one is in use.
#[derive(Default)]
pub struct Output {
    /// The monitor the lookup below is for.
    monitor: Option<HMONITOR>,
    /// `None`: not looked up yet; `Some(None)`: not in HDR mode (or no room above SDR white, or
    /// the swap chain could not be made there).
    looked_up: Option<Option<HdrTarget>>,
    presenter: Option<Presenter>,
    /// Things worth a line in the trace, for the window to pass on.
    notes: Vec<String>,
}

impl Output {
    /// How to draw for the window's monitor: `Some` when it is in HDR mode with room above SDR
    /// white. Looked up once per monitor (until [`Self::forget`]).
    pub fn target(&mut self, hwnd: HWND) -> Option<HdrTarget> {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if self.monitor != Some(monitor) {
            self.monitor = Some(monitor);
            self.looked_up = None;
        }
        *self.looked_up.get_or_insert_with(|| {
            let t = Instant::now();
            let found = hdr_monitor(monitor);
            let target = found.and_then(|m| m.target());
            self.notes.push(match found {
                Some(m) => format!(
                    "monitor in HDR mode: SDR white {:.0} nits, peak {:.0} nits{} (looked up in {:.1} ms)",
                    m.sdr_white_nits,
                    m.peak_nits,
                    if target.is_some() { "" } else { ", no room above SDR white" },
                    t.elapsed().as_secs_f64() * 1000.0
                ),
                None => format!("monitor not in HDR mode (looked up in {:.1} ms)", t.elapsed().as_secs_f64() * 1000.0),
            });
            target
        })
    }

    /// The display configuration changed (HDR switched on or off, the SDR white level, monitors):
    /// look again next time.
    pub fn forget(&mut self) {
        self.monitor = None;
        self.looked_up = None;
    }

    /// The window moved: whether it is now on another monitor than the one looked up (which is
    /// then forgotten), so the frame should be drawn again for it.
    pub fn moved(&mut self, hwnd: HWND) -> bool {
        let Some(old) = self.monitor else { return false };
        let now = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if now == old {
            return false;
        }
        self.forget();
        true
    }

    /// Shows `frame` through the swap chain (making it first). On failure the swap chain is
    /// given up for this monitor (the frame should be drawn again without HDR) and `false`
    /// returned.
    pub fn present(&mut self, hwnd: HWND, frame: &Frame) -> bool {
        if self.presenter.is_none() {
            let t = Instant::now();
            match Presenter::new(hwnd) {
                Ok(p) => {
                    self.notes.push(format!("HDR swap chain made in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0));
                    self.presenter = Some(p);
                }
                Err(e) => return self.give_up(&format!("HDR swap chain could not be made: {e}")),
            }
        }
        let p = self.presenter.as_mut().expect("made above");
        match p.present(frame) {
            Ok(()) => true,
            Err(e) => self.give_up(&format!("HDR frame could not be shown: {e}")),
        }
    }

    fn give_up(&mut self, why: &str) -> bool {
        self.notes.push(why.to_string());
        crate::diag::log(why);
        self.presenter = None;
        self.looked_up = Some(None);
        false
    }

    /// Back to GDI: releases the swap chain and the device (call after GDI has painted the
    /// frame, so nothing old shows when the swap chain goes).
    pub fn release(&mut self) {
        if self.presenter.take().is_some() {
            self.notes.push("HDR swap chain released".into());
        }
    }

    pub fn in_use(&self) -> bool {
        self.presenter.is_some()
    }

    /// Trace lines gathered since the last call.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

/// The GDI device name of `monitor` (`\\.\DISPLAY1`), without the terminating nul.
pub fn device_name(monitor: HMONITOR) -> Option<Vec<u16>> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
        return None;
    }
    let d = &info.szDevice;
    Some(d[..d.iter().position(|&c| c == 0).unwrap_or(d.len())].to_vec())
}

/// Advanced colour bit: on (HDR, or automatic colour management of an SDR monitor).
const ADVANCED_COLOUR_ENABLED: u32 = 0b10;
/// Advanced colour bit: wide colour enforced (an SDR monitor with automatic colour management,
/// not HDR).
const WIDE_COLOUR_ENFORCED: u32 = 0b100;

/// The display configuration path of the monitor whose GDI device is `device`, and its advanced
/// colour bits.
fn advanced_colour_bits(device: &[u16]) -> Option<(DISPLAYCONFIG_PATH_INFO, u32)> {
    let path = active_paths().into_iter().find(|p| source_name(p).is_some_and(|n| n == device))?;
    let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
        header: header::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
            &path,
        ),
        ..Default::default()
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut color.header) } != 0 {
        return None;
    }
    Some((path, unsafe { color.Anonymous.value }))
}

/// Whether Windows composes the monitor whose GDI device is `device` in advanced colour: HDR
/// mode, or automatic colour management of an SDR monitor. Windows then converts what the window
/// shows from sRGB to the monitor itself, so pixels must stay sRGB.
pub fn advanced_colour(device: &[u16]) -> bool {
    advanced_colour_bits(device).is_some_and(|(_, bits)| bits & ADVANCED_COLOUR_ENABLED != 0)
}

/// What `monitor` reports when it is in HDR mode (not merely colour-managed SDR).
fn hdr_monitor(monitor: HMONITOR) -> Option<HdrMonitor> {
    let (path, bits) = advanced_colour_bits(&device_name(monitor)?)?;
    if bits & ADVANCED_COLOUR_ENABLED == 0 || bits & WIDE_COLOUR_ENFORCED != 0 {
        return None;
    }
    let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
        header: header::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, &path),
        ..Default::default()
    };
    // in thousandths of 80 nits
    let sdr_white_nits = if unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == 0 && white.SDRWhiteLevel > 0 {
        white.SDRWhiteLevel as f32 * 80.0 / 1000.0
    } else {
        80.0
    };
    let peak_nits = peak_nits(monitor).unwrap_or(UNKNOWN_PEAK_NITS).max(sdr_white_nits);
    Some(HdrMonitor { sdr_white_nits, peak_nits })
}

fn header<T>(
    kind: windows::Win32::Devices::Display::DISPLAYCONFIG_DEVICE_INFO_TYPE,
    path: &DISPLAYCONFIG_PATH_INFO,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: path.targetInfo.adapterId,
        id: path.targetInfo.id,
    }
}

/// The display configuration's active paths (source to monitor).
fn active_paths() -> Vec<DISPLAYCONFIG_PATH_INFO> {
    // the configuration can change between the two calls: then ask again
    for _ in 0..3 {
        let (mut np, mut nm) = (0u32, 0u32);
        if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) }.is_err() {
            return Vec::new();
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        let r = unsafe {
            QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None)
        };
        if r.is_ok() {
            paths.truncate(np as usize);
            return paths;
        }
    }
    Vec::new()
}

/// The GDI device name (`\\.\DISPLAY1`) of a path's source.
fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<Vec<u16>> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut name.header) } != 0 {
        return None;
    }
    let n = &name.viewGdiDeviceName;
    Some(n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())].to_vec())
}

/// The peak brightness DXGI reports for `monitor`, in nits.
fn peak_nits(monitor: HMONITOR) -> Option<f32> {
    unsafe {
        let factory: IDXGIFactory1 = system::create_dxgi_factory().ok()?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if output.GetDesc().is_ok_and(|d| d.Monitor == monitor) {
                    let desc = output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok()?;
                    return (desc.MaxLuminance > 0.0).then_some(desc.MaxLuminance);
                }
                o += 1;
            }
            a += 1;
        }
        None
    }
}

/// A Direct3D device and an scRGB swap chain composed over the window.
struct Presenter {
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    /// A strip of the frame in scRGB, on its way to the swap chain.
    strip: Vec<[u16; 4]>,
    /// The two CPU-writable strips it goes through, as wide as the frame.
    strips: Vec<ID3D11Texture2D>,
    size: (u32, u32),
    composition: IDCompositionDevice,
    target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    /// The visual is shown (committed once the first frame is in the swap chain).
    shown: bool,
}

impl Presenter {
    fn new(hwnd: HWND) -> windows::core::Result<Self> {
        unsafe {
            let (device, context) = system::create_device()?;
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                // the first frame sets the size
                Width: 8,
                Height: 8,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap_chain = factory.CreateSwapChainForComposition(&device, &desc, None)?;
            swap_chain.cast::<IDXGISwapChain3>()?.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)?;
            let composition: IDCompositionDevice = system::create_composition(&dxgi)?;
            // under the window's child windows, over its GDI content
            let target = composition.CreateTargetForHwnd(hwnd, false)?;
            let visual = composition.CreateVisual()?;
            visual.SetContent(&swap_chain)?;
            target.SetRoot(&visual)?;
            Ok(Self {
                context,
                swap_chain,
                strip: Vec::new(),
                strips: Vec::new(),
                size: (8, 8),
                composition,
                target,
                _visual: visual,
                shown: false,
            })
        }
    }

    fn present(&mut self, frame: &Frame) -> windows::core::Result<()> {
        let size = (frame.width(), frame.height());
        unsafe {
            if size != self.size {
                self.swap_chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                self.size = size;
            }
            let (w, h) = (size.0 as usize, size.1 as usize);
            if self.strips.first().is_none_or(|t| texture_width(t) != size.0) {
                self.strips = Vec::new();
                let device = self.context.GetDevice()?;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: STRIP_ROWS as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                for _ in 0..2 {
                    let mut texture = None;
                    device.CreateTexture2D(&desc, None, Some(&mut texture))?;
                    self.strips.push(texture.ok_or_else(windows::core::Error::empty)?);
                }
            }
            self.strip.resize(w * STRIP_ROWS, [0; 4]);
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            for (n, top) in (0..h).step_by(STRIP_ROWS).enumerate() {
                let rows = top..(top + STRIP_ROWS).min(h);
                let strip = &mut self.strip[..rows.len() * w];
                frame.scrgb_into(rows.clone(), strip);
                // waits while the GPU still copies from this texture (two strips back)
                let texture = &self.strips[n % 2];
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(texture, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
                let pitch = mapped.RowPitch as usize;
                if pitch >= w * 8 && !mapped.pData.is_null() {
                    for (j, row) in strip.chunks_exact(w).enumerate() {
                        let dst = mapped.pData.cast::<u8>().add(j * pitch).cast::<[u16; 4]>();
                        std::ptr::copy_nonoverlapping(row.as_ptr(), dst, w);
                    }
                }
                self.context.Unmap(texture, 0);
                let area = D3D11_BOX { left: 0, top: 0, front: 0, right: w as u32, bottom: rows.len() as u32, back: 1 };
                self.context.CopySubresourceRegion(&back, 0, 0, top as u32, 0, texture, 0, Some(&area));
            }
            self.swap_chain.Present(1, DXGI_PRESENT(0)).ok()?;
            // the first frame: show the visual now that it has content
            if !self.shown {
                self.composition.Commit()?;
                self.shown = true;
            }
            Ok(())
        }
    }
}

/// Width of a texture.
fn texture_width(t: &ID3D11Texture2D) -> u32 {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut desc) };
    desc.Width
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // take the swap chain off the window at once (GDI has painted what goes under it)
        unsafe {
            let _ = self.target.SetRoot(None::<&IDCompositionVisual>);
            let _ = self.composition.Commit();
            // Direct3D frees resources only once the work queued on them is done
            self.strips = Vec::new();
            self.context.ClearState();
            self.context.Flush();
        }
    }
}

/// The entry points of the graphics DLLs, found when first called. Linked like the rest of the
/// Windows API, dxgi.dll, d3d11.dll and dcomp.dll would load with every start of the viewer;
/// this way they load only when a picture with highlights goes on an HDR monitor.
mod system {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION, ID3D11Device, ID3D11DeviceContext,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    use windows::core::{Error, GUID, HRESULT, Interface, PCSTR, PCWSTR, Result, s, w};

    /// `name` in the system DLL `dll` (loaded from System32 only, and kept loaded).
    unsafe fn find(dll: PCWSTR, name: PCSTR) -> Result<unsafe extern "system" fn() -> isize> {
        unsafe {
            let module = LoadLibraryExW(dll, None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            GetProcAddress(module, name).ok_or_else(Error::from_thread)
        }
    }

    /// The interface a creation function wrote, which must not be null.
    unsafe fn from_raw<T: Interface>(raw: *mut c_void) -> Result<T> {
        if raw.is_null() { Err(Error::empty()) } else { Ok(unsafe { T::from_raw(raw) }) }
    }

    /// `CreateDXGIFactory1`.
    pub unsafe fn create_dxgi_factory<T: Interface>() -> Result<T> {
        type F = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;
        unsafe {
            let f: F = std::mem::transmute(find(w!("dxgi.dll"), s!("CreateDXGIFactory1"))?);
            let mut out = null_mut();
            f(&T::IID, &mut out).ok()?;
            from_raw(out)
        }
    }

    /// `D3D11CreateDevice` on the default adapter, with its immediate context.
    pub unsafe fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        type F = unsafe extern "system" fn(
            *mut c_void,
            D3D_DRIVER_TYPE,
            HMODULE,
            D3D11_CREATE_DEVICE_FLAG,
            *const D3D_FEATURE_LEVEL,
            u32,
            u32,
            *mut *mut c_void,
            *mut D3D_FEATURE_LEVEL,
            *mut *mut c_void,
        ) -> HRESULT;
        unsafe {
            let f: F = std::mem::transmute(find(w!("d3d11.dll"), s!("D3D11CreateDevice"))?);
            let (mut device, mut context) = (null_mut(), null_mut());
            f(
                null_mut(),
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                null(),
                0,
                D3D11_SDK_VERSION,
                &mut device,
                null_mut(),
                &mut context,
            )
            .ok()?;
            if device.is_null() || context.is_null() {
                return Err(Error::empty());
            }
            Ok((ID3D11Device::from_raw(device), ID3D11DeviceContext::from_raw(context)))
        }
    }

    /// `DCompositionCreateDevice`.
    pub unsafe fn create_composition<T: Interface>(dxgi: &IDXGIDevice) -> Result<T> {
        type F = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
        unsafe {
            let f: F = std::mem::transmute(find(w!("dcomp.dll"), s!("DCompositionCreateDevice"))?);
            let mut out = null_mut();
            f(dxgi.as_raw(), &T::IID, &mut out).ok()?;
            from_raw(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headroom_is_peak_over_sdr_white() {
        let m = HdrMonitor { sdr_white_nits: 240.0, peak_nits: 960.0 };
        assert_eq!(m.target(), Some(HdrTarget { headroom: 4.0, sdr_white: 3.0 }));
        // SDR white turned up to the peak: nothing to gain
        assert_eq!(HdrMonitor { sdr_white_nits: 400.0, peak_nits: 420.0 }.target(), None);
    }

    /// The swap chain path on a hidden window: the frame arrives as scRGB half floats, at SDR
    /// white for 8-bit content, and follows the window's size. (Whether the monitor is in HDR
    /// mode does not matter to the swap chain; skipped where there is no Direct3D device.)
    #[test]
    fn a_frame_reaches_the_swap_chain_in_scrgb() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED};
        use windows::core::w;

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("hdr test"),
                WS_OVERLAPPED,
                0,
                0,
                64,
                64,
                None,
                None,
                None,
                None,
            )
        }
        .expect("a hidden window");
        let mut p = match Presenter::new(hwnd) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("no Direct3D device here, skipped: {e}");
                unsafe { DestroyWindow(hwnd).ok() };
                return;
            }
        };
        let read_back = |p: &Presenter| -> Vec<[u16; 4]> {
            let (w, h) = p.size;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            unsafe {
                let mut staging = None;
                p.context.GetDevice().unwrap().CreateTexture2D(&desc, None, Some(&mut staging)).unwrap();
                let staging = staging.unwrap();
                // flip-sequential buffers keep their contents: with the same frame presented
                // twice, the next back buffer holds it
                let back: ID3D11Texture2D = p.swap_chain.GetBuffer(0).unwrap();
                p.context.CopyResource(&staging, &back);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                p.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
                let stride = mapped.RowPitch as usize / 8;
                let all =
                    std::slice::from_raw_parts(mapped.pData.cast::<[u16; 4]>(), stride * (h as usize - 1) + w as usize);
                let px = (0..h as usize).flat_map(|y| all[y * stride..y * stride + w as usize].to_vec()).collect();
                p.context.Unmap(&staging, 0);
                px
            }
        };
        let style = crate::raster::Style { background: [255, 255, 255], ..Default::default() };
        let mut frame = Frame::new(5, 3);
        frame.set_hdr(Some(HdrTarget { headroom: 4.0, sdr_white: 2.5 }));
        crate::raster::render(&mut frame, &[], None, &style);
        p.present(&frame).expect("presented");
        p.present(&frame).expect("presented again");
        assert_eq!(p.size, (5, 3));
        // white at SDR white: scRGB 2.5 is 0x4100 as a half float, alpha 1.0
        assert!(read_back(&p).iter().all(|px| *px == [0x4100, 0x4100, 0x4100, 0x3c00]));
        // the window grew, and the frame with it
        frame.resize(7, 4);
        crate::raster::render(&mut frame, &[], None, &crate::raster::Style { background: [0, 0, 0], ..style });
        p.present(&frame).expect("presented after a resize");
        p.present(&frame).expect("presented again");
        assert_eq!(p.size, (7, 4));
        assert!(read_back(&p).iter().all(|px| *px == [0, 0, 0, 0x3c00]));
        // taller than a strip: every strip lands in its place
        frame.resize(3, STRIP_ROWS as u32 * 2 + 5);
        crate::raster::render(&mut frame, &[], None, &style);
        let plate = crate::raster::Label { width: 0, height: 0, coverage: vec![] };
        crate::raster::draw_label(&mut frame, &plate, 0, (1, 1));
        p.present(&frame).unwrap();
        p.present(&frame).unwrap();
        let mut want = vec![[0u16; 4]; 3 * frame.height() as usize];
        frame.scrgb_into(0..frame.height() as usize, &mut want);
        assert_eq!(read_back(&p), want);
        drop(p);
        unsafe { DestroyWindow(hwnd).unwrap() };
    }
}
