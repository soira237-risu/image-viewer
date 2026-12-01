//! The colour profile of the monitor the window is on, so pictures are shown in its colour space
//! (Display P3, Adobe RGB …) instead of being taken for sRGB ([`iv_codec::color::to_display`]).
//!
//! The profile is the one Windows associates with the monitor (Settings → Display → Colour
//! profile, or Colour Management), found through the monitor's GDI device: `GetICMProfileW` on a
//! device context for it. `GetICMProfileW` is in the Windows crate's `UI_ColorSystem` part, which
//! this crate does not otherwise need, so it is looked up in gdi32.dll (System32 only) at run time.
//!
//! When Windows composes the monitor in advanced colour (HDR mode, or automatic colour management
//! of an SDR monitor), Windows itself converts the window's sRGB output to the monitor; converting
//! to the monitor's profile as well would apply it twice, so pixels then stay sRGB.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iv_codec::DisplayProfile;
use windows::Win32::Graphics::Gdi::{CreateDCW, DeleteDC, HDC, HMONITOR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{PCWSTR, s, w};

use super::hdr;

/// The largest profile file read. Monitor profiles are a few kilobytes (a calibrated one with
/// large LUTs some hundreds); anything bigger is not one.
const MAX_PROFILE_BYTES: u64 = 16 * 1024 * 1024;

/// What the monitor's colour space was found to be.
#[derive(Clone, Debug)]
pub struct MonitorColour {
    /// The profile to convert pixels to; `None` for sRGB.
    pub profile: Option<Arc<DisplayProfile>>,
    /// How that was decided, for the trace.
    pub note: String,
}

/// Follows the monitor the window is on, remembering the profiles read (by device and file).
#[derive(Default)]
pub struct Tracker {
    /// The monitor last looked up.
    monitor: Option<HMONITOR>,
    /// Profiles read, by monitor device and profile file; `None`: unusable or sRGB.
    profiles: HashMap<(Vec<u16>, PathBuf), Option<Arc<DisplayProfile>>>,
}

impl Tracker {
    /// The colour space of `monitor`, when it is not the monitor looked up last (`None` then: no
    /// change).
    pub fn update(&mut self, monitor: HMONITOR) -> Option<MonitorColour> {
        if self.monitor == Some(monitor) {
            return None;
        }
        self.monitor = Some(monitor);
        let t = std::time::Instant::now();
        let mut found = self.look_up(monitor);
        found.note += &format!(" (looked up in {:.1} ms)", t.elapsed().as_secs_f64() * 1000.0);
        Some(found)
    }

    /// The display configuration changed (monitors, HDR or colour management switched, a new
    /// profile): look everything up again.
    pub fn forget(&mut self) {
        self.monitor = None;
        self.profiles.clear();
    }

    fn look_up(&mut self, monitor: HMONITOR) -> MonitorColour {
        let srgb = |note: String| MonitorColour { profile: None, note };
        let Some(device) = hdr::device_name(monitor) else {
            return srgb("monitor colour: unknown monitor, sRGB".into());
        };
        let name = String::from_utf16_lossy(&device);
        if hdr::advanced_colour(&device) {
            return srgb(format!("monitor colour: {name} in advanced colour (HDR or automatic), Windows manages it"));
        }
        let Some(path) = profile_path(&device) else {
            return srgb(format!("monitor colour: {name} has no colour profile, sRGB"));
        };
        let profile = self.profiles.entry((device, path.clone())).or_insert_with(|| read_profile(&path)).clone();
        let note = match &profile {
            Some(_) => format!("monitor colour: {name} profile {}", path.display()),
            None => format!("monitor colour: {name} profile {} is sRGB or unusable, sRGB", path.display()),
        };
        MonitorColour { profile, note }
    }
}

/// The ICC profile file Windows associates with the monitor whose GDI device is `device`.
fn profile_path(device: &[u16]) -> Option<PathBuf> {
    type GetIcmProfileW = unsafe extern "system" fn(HDC, *mut u32, *mut u16) -> i32;
    let mut name: Vec<u16> = device.to_vec();
    name.push(0);
    unsafe {
        let module = LoadLibraryExW(w!("gdi32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let get: GetIcmProfileW = std::mem::transmute(GetProcAddress(module, s!("GetICMProfileW"))?);
        let dc = CreateDCW(PCWSTR(name.as_ptr()), PCWSTR(name.as_ptr()), PCWSTR::null(), None);
        if dc.is_invalid() {
            return None;
        }
        // a path longer than this is asked again at the size Windows says it needs
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let mut ok = get(dc, &mut len, buf.as_mut_ptr()) != 0;
        if !ok && len as usize > buf.len() && len <= 32 * 1024 {
            buf = vec![0u16; len as usize];
            ok = get(dc, &mut len, buf.as_mut_ptr()) != 0;
        }
        let _ = DeleteDC(dc);
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (end > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    }
}

/// The profile in the file `path`, when it is a usable RGB monitor profile other than sRGB.
fn read_profile(path: &Path) -> Option<Arc<DisplayProfile>> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return None;
    }
    DisplayProfile::from_icc(&bytes).filter(|p| !p.is_srgb()).map(Arc::new)
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};

    use super::*;

    /// The primary monitor's profile, whatever it is (none, sRGB, wide gamut, HDR mode): found
    /// without a panic, once per monitor until forgotten.
    #[test]
    fn the_primary_monitor_is_looked_up_once() {
        let primary = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let mut tracker = Tracker::default();
        let first = tracker.update(primary).expect("a new monitor is looked up");
        eprintln!("{} ({})", first.note, if first.profile.is_some() { "wide gamut" } else { "sRGB" });
        assert!(first.profile.as_ref().is_none_or(|p| !p.is_srgb()), "an sRGB profile is no profile");
        assert!(tracker.update(primary).is_none(), "the same monitor again changes nothing");
        tracker.forget();
        let again = tracker.update(primary).expect("looked up again after a display change");
        assert_eq!(again.profile.map(|p| p.icc().to_vec()), first.profile.map(|p| p.icc().to_vec()));

        // the profile Windows associates with it, read whether or not advanced colour is on
        let device = hdr::device_name(primary).expect("the primary monitor has a GDI device");
        match profile_path(&device) {
            Some(path) => {
                let profile = read_profile(&path);
                eprintln!("{}: {} ({:?})", String::from_utf16_lossy(&device), path.display(), profile);
                assert!(path.is_absolute(), "{}", path.display());
            }
            None => eprintln!("{}: no colour profile", String::from_utf16_lossy(&device)),
        }
    }

    #[test]
    fn unusable_profile_files_mean_srgb() {
        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage.icc");
        std::fs::write(&garbage, b"not an ICC profile at all").unwrap();
        assert!(read_profile(&garbage).is_none());
        assert!(read_profile(&dir.path().join("missing.icc")).is_none());
        // Windows' own profiles: sRGB is no conversion; a CMYK printer profile is no monitor's
        let colour = Path::new(r"C:\Windows\System32\spool\drivers\color");
        for name in ["sRGB Color Space Profile.icm", "RSWOP.icm"] {
            let path = colour.join(name);
            if path.exists() {
                assert!(read_profile(&path).is_none(), "{name}");
            }
        }
    }

    #[test]
    fn an_unknown_device_has_no_profile() {
        let bogus: Vec<u16> = r"\\.\NO-SUCH-DISPLAY".encode_utf16().collect();
        assert_eq!(profile_path(&bogus), None);
        assert!(!hdr::advanced_colour(&bogus));
    }
}
