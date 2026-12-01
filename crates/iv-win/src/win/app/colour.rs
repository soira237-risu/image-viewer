//! Showing pictures in the colour space of the monitor the window is on (see `monitor_icc`).

use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};

use super::super::monitor_icc::MonitorColour;
use super::*;

/// Monitor colour management.
impl App {
    /// The window is on `monitor` (or is about to be, at startup): pictures are converted to its
    /// colour profile from now on. When that differs from the one in use, the image on screen is
    /// decoded again for it (the old pixels stay up until the new ones arrive).
    pub fn watch_monitor(&mut self, monitor: HMONITOR) {
        if let Some(found) = self.monitor_colour.update(monitor) {
            self.use_monitor_colour(found);
        }
    }

    /// Converts pictures to `found` from now on.
    fn use_monitor_colour(&mut self, found: MonitorColour) {
        self.trace.mark(&found.note);
        if self.pipeline.set_display_profile(found.profile) {
            self.trace.mark("display colour profile changed: decoding again for it");
            self.redecode_for_monitor();
        }
    }

    /// The window moved, perhaps onto another monitor.
    pub fn window_moved(&mut self, hwnd: HWND) {
        self.watch_monitor(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) });
    }

    /// The display configuration changed (monitors, HDR or colour management switched on or off,
    /// another profile chosen): looks the profile up again.
    pub fn display_changed(&mut self, hwnd: HWND) {
        self.monitor_colour.forget();
        self.window_moved(hwnd);
    }

    /// Asks for the current image (and the facing page) again after the pipeline dropped what it
    /// had decoded for the old monitor. What is on screen stays, marked stale, so nothing
    /// flickers, the view keeps its zoom and the edits stay.
    fn redecode_for_monitor(&mut self) {
        let Some(cur) = self.current.as_mut() else { return };
        let path = cur.path.clone();
        cur.full = None;
        cur.preview = None;
        if let Some(d) = self.display.as_mut().filter(|d| d.path == path) {
            d.kind = Shown::Preview;
            if let Some(second) = d.second.as_mut() {
                second.stale = true;
            }
        }
        self.request(path);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use iv_codec::DisplayProfile;

    use super::*;
    use crate::keymap::Keymap;
    use crate::settings::Settings;
    use crate::trace::Trace;

    /// A minimal ICC v2 monitor profile: Display P3's primaries (adapted to D50), gamma 2.2.
    fn wide_gamut_icc() -> Vec<u8> {
        let s15 = |v: f64| ((v * 65536.0).round() as i32).to_be_bytes();
        let xyz = |x: f64, y: f64, z: f64| [b"XYZ ".as_slice(), &[0; 4], &s15(x), &s15(y), &s15(z)].concat();
        let curve = [b"curv".as_slice(), &[0; 4], &1u32.to_be_bytes(), &563u16.to_be_bytes(), &[0; 2]].concat();
        let tags: [(&[u8; 4], Vec<u8>); 7] = [
            (b"rXYZ", xyz(0.5151, 0.2412, -0.0011)),
            (b"gXYZ", xyz(0.2920, 0.6922, 0.0419)),
            (b"bXYZ", xyz(0.1571, 0.0666, 0.7841)),
            (b"wtpt", xyz(0.9642, 1.0, 0.8249)),
            (b"rTRC", curve.clone()),
            (b"gTRC", curve.clone()),
            (b"bTRC", curve),
        ];
        let mut data = Vec::new();
        let mut table = (tags.len() as u32).to_be_bytes().to_vec();
        let first = 128 + 4 + 12 * tags.len();
        for (sig, body) in &tags {
            table.extend_from_slice(*sig);
            table.extend_from_slice(&((first + data.len()) as u32).to_be_bytes());
            table.extend_from_slice(&(body.len() as u32).to_be_bytes());
            data.extend_from_slice(body);
        }
        let size = 128 + table.len() + data.len();
        let mut header = vec![0u8; 128];
        header[0..4].copy_from_slice(&(size as u32).to_be_bytes());
        header[8..12].copy_from_slice(&0x0210_0000u32.to_be_bytes());
        header[12..16].copy_from_slice(b"mntr");
        header[16..20].copy_from_slice(b"RGB ");
        header[20..24].copy_from_slice(b"XYZ ");
        header[36..40].copy_from_slice(b"acsp");
        header[68..80].copy_from_slice(&[s15(0.9642), s15(1.0), s15(0.8249)].concat());
        [header, table, data].concat()
    }

    fn write_red_png(path: &std::path::Path) {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, 4, 4);
        enc.set_color(png::ColorType::Rgb);
        enc.write_header().unwrap().write_image_data(&[255, 0, 0].repeat(16)).unwrap();
        std::fs::write(path, out).unwrap();
    }

    /// Drains the app until the current image's full decode is in.
    fn wait_for_full(app: &mut App) -> Arc<Decoded> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.drain();
            if let Some(full) = app.current.as_ref().and_then(|c| c.full.clone()) {
                return full;
            }
            assert!(Instant::now() < deadline, "the image never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The window moving onto a wide-gamut monitor decodes the image on screen again for it: the
    /// old pixels stay up meanwhile (marked stale), then the converted ones replace them.
    #[test]
    fn a_new_monitor_profile_decodes_the_image_on_screen_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("red.png");
        write_red_png(&file);
        let mut app = App::new(Keymap::defaults(), Trace::new(Instant::now(), false), Settings::default(), None, true);
        app.open(file.clone());
        let srgb = wait_for_full(&mut app);
        assert_eq!(&srgb.image.data()[..4], &[255, 0, 0, 255]);
        assert_eq!(app.display.as_ref().map(|d| d.kind), Some(Shown::Full));

        let profile = DisplayProfile::from_icc(&wide_gamut_icc()).expect("the hand-made profile reads");
        assert!(!profile.is_srgb());
        app.use_monitor_colour(MonitorColour { profile: Some(Arc::new(profile)), note: "test".into() });
        let d = app.display.as_ref().expect("the old pixels stay on screen");
        assert_eq!((d.path.as_path(), d.kind), (file.as_path(), Shown::Preview), "marked stale");
        assert!(app.current.as_ref().is_some_and(|c| c.full.is_none()));

        let wide = wait_for_full(&mut app);
        let px = &wide.image.data()[..4];
        assert!(px[0] < 245 && px[1] > 20 && px[3] == 255, "sRGB red narrowed for the wide-gamut monitor: {px:?}");
        app.drain();
        assert_eq!(app.display.as_ref().map(|d| d.kind), Some(Shown::Full));

        // the same profile again is no change: nothing is decoded again
        let again = DisplayProfile::from_icc(&wide_gamut_icc()).unwrap();
        app.use_monitor_colour(MonitorColour { profile: Some(Arc::new(again)), note: "test".into() });
        assert!(app.current.as_ref().is_some_and(|c| c.full.is_some()));
        // back to sRGB
        app.use_monitor_colour(MonitorColour { profile: None, note: "test".into() });
        assert_eq!(&wait_for_full(&mut app).image.data()[..4], &[255, 0, 0, 255]);
    }
}
