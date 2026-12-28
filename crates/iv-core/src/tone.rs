//! Tone mapping of float (HDR) pixels for screens that show less light than they hold.
//!
//! Float images (OpenEXR, Radiance HDR, float JPEG XL) are linear light where 1.0 is SDR white
//! (diffuse white); highlights go above it. A screen shows light up to a peak: 1.0 on an SDR
//! screen, a few times that on an HDR one. [`ToneCurve`] fits the image into that peak: light up
//! to a knee passes unchanged, and above it a smooth shoulder brings the image's own highlight
//! peak ([`hdr_peak`]) down to the screen's. Colours are scaled as a whole by what the curve does
//! to their brightest channel, so hues do not shift and no channel clips.
//!
//! The viewer keeps float images as 8-bit pixels mapped for an SDR screen plus an [`HdrGain`]:
//! how much each pixel was darkened, so an HDR screen can bring the highlights back.

use std::sync::Arc;

use rayon::prelude::*;

use crate::{Error, PARALLEL_PIXELS, Result, split_across_threads};

/// Share of the screen's peak below which light passes unchanged.
const KNEE: f32 = 0.5;
/// Share of the (visible) pixels allowed above the estimated highlight peak: a few stray bright
/// pixels (a specular glint, a hot pixel) do not darken the whole image.
const PEAK_OUTLIERS: f64 = 0.001;
/// Histogram resolution of [`hdr_peak`]: bins per stop (doubling of light).
const BINS_PER_STOP: f32 = 8.0;
/// Highest brightness, in stops above SDR white, [`hdr_peak`] tells apart (and [`HdrGain`]
/// encodes): 2^16 is the largest finite half float.
const MAX_STOPS: f32 = 16.0;

/// A brightness curve for linear light: identity up to a knee, then a rational shoulder that
/// meets `peak_out` at `peak_in` with no kink, and clips beyond.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToneCurve {
    knee: f32,
    peak_out: f32,
    /// `1 / (peak_out - knee) - 1 / (peak_in - knee)`; zero when nothing is compressed.
    bend: f32,
}

impl ToneCurve {
    /// No compression; light above 1.0 clips (hue kept).
    pub const SDR_CLIP: ToneCurve = ToneCurve { knee: 1.0, peak_out: 1.0, bend: 0.0 };

    /// Maps an image whose highlights reach `peak_in` to a screen that shows up to `peak_out`
    /// (both in multiples of SDR white). An image that fits passes unchanged.
    pub fn new(peak_in: f32, peak_out: f32) -> Self {
        let peak_out = if peak_out.is_finite() { peak_out.max(1e-3) } else { 1.0 };
        if peak_in.is_nan() || peak_in <= peak_out {
            return ToneCurve { knee: peak_out, peak_out, bend: 0.0 };
        }
        let knee = KNEE * peak_out;
        let bend = 1.0 / (peak_out - knee) - 1.0 / (peak_in.min(f32::MAX) - knee);
        ToneCurve { knee, peak_out, bend }
    }

    /// The screen's peak this curve maps to.
    pub fn peak_out(&self) -> f32 {
        self.peak_out
    }

    /// Whether the curve changes any light at or below its output peak.
    pub fn compresses(&self) -> bool {
        self.bend > 0.0
    }

    /// The curve applied to one brightness.
    pub fn map(&self, m: f32) -> f32 {
        if m <= self.knee {
            return m;
        }
        let x = m - self.knee;
        (self.knee + x / (1.0 + x * self.bend)).min(self.peak_out)
    }

    /// Linear RGB with the curve applied to its brightest channel and the others scaled alike.
    /// Negative and NaN components become 0.
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let rgb = rgb.map(clean);
        let m = rgb[0].max(rgb[1]).max(rgb[2]);
        if m <= self.knee {
            return rgb;
        }
        let k = self.map(m) / m;
        rgb.map(|c| c * k)
    }

    /// How much [`Self::apply`] darkens `rgb` (1 when it does not): the factor to multiply the
    /// result by to get `rgb` back.
    pub fn gain(&self, rgb: [f32; 3]) -> f32 {
        let m = rgb.map(clean).into_iter().fold(0.0, f32::max);
        if m <= self.knee { 1.0 } else { m / self.map(m) }
    }
}

/// A sample as light: no negative (out of gamut) or undefined amounts, at most 2^16.
fn clean(c: f32) -> f32 {
    if c > 0.0 { c.min(65504.0) } else { 0.0 }
}

/// Brightness the highlights of linear RGBA float `samples` reach, in multiples of SDR white (at
/// least 1): the brightest channel of the brightest pixels, leaving out the brightest
/// [`PEAK_OUTLIERS`] of the visible pixels. Fully transparent pixels do not count.
pub fn hdr_peak(samples: &[f32]) -> f32 {
    fn add_pixels(h: &mut PeakHistogram, pixels: &[[f32; 4]]) {
        for p in pixels {
            if p[3].is_nan() || p[3] <= 0.0 {
                continue;
            }
            h.add(p[0].max(p[1]).max(p[2]));
        }
    }
    let pixels = samples.as_chunks::<4>().0;
    if split_across_threads(pixels.len()) {
        pixels
            .par_chunks(PARALLEL_PIXELS)
            .map(|chunk| {
                let mut h = PeakHistogram::default();
                add_pixels(&mut h, chunk);
                h
            })
            .reduce(PeakHistogram::default, |a, b| a.merge(&b))
            .peak()
    } else {
        let mut h = PeakHistogram::default();
        add_pixels(&mut h, pixels);
        h.peak()
    }
}

const PEAK_BINS: usize = (MAX_STOPS * BINS_PER_STOP) as usize;

/// What [`hdr_peak`] counts, for images whose light is worked out pixel by pixel (a gain map
/// applied to an SDR picture) rather than held as float samples: add the brightest channel of
/// every visible pixel, in multiples of SDR white, then ask for the [`Self::peak`]. Histograms
/// filled in parallel are [`Self::merge`]d.
#[derive(Clone)]
pub struct PeakHistogram {
    bins: [u64; PEAK_BINS],
    visible: u64,
}

impl Default for PeakHistogram {
    fn default() -> Self {
        Self { bins: [0; PEAK_BINS], visible: 0 }
    }
}

impl PeakHistogram {
    /// One visible pixel whose brightest channel is `m` (NaN and negative count as black).
    pub fn add(&mut self, m: f32) {
        self.visible += 1;
        let m = clean(m);
        if m > 1.0 {
            self.bins[((m.log2() * BINS_PER_STOP) as usize).min(PEAK_BINS - 1)] += 1;
        }
    }

    /// Both histograms' pixels in one.
    pub fn merge(mut self, other: &Self) -> Self {
        for (a, b) in self.bins.iter_mut().zip(&other.bins) {
            *a += b;
        }
        self.visible += other.visible;
        self
    }

    /// [`hdr_peak`] of the pixels added.
    pub fn peak(&self) -> f32 {
        let allowed = (self.visible as f64 * PEAK_OUTLIERS) as u64;
        let mut above = 0u64;
        for (i, &n) in self.bins.iter().enumerate().rev() {
            above += n;
            if above > allowed {
                // the top of this bin: the pixels in it stay below the peak
                return ((i + 1) as f32 / BINS_PER_STOP).exp2();
            }
        }
        1.0
    }
}

impl std::fmt::Debug for PeakHistogram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeakHistogram").field("visible", &self.visible).field("peak", &self.peak()).finish()
    }
}

/// Per-pixel brightening that turns float pixels mapped for an SDR screen back into the light
/// the image holds: `original = sdr_linear × gain`. Stored as `log2(gain) / 16` in 16 bits
/// (1/4096 of a stop), the same size as the image.
#[derive(Clone)]
pub struct HdrGain {
    width: u32,
    height: u32,
    /// Brightness the image's highlights reach ([`hdr_peak`]), in multiples of SDR white.
    peak: f32,
    data: Arc<Vec<u16>>,
}

impl HdrGain {
    /// Wraps `width × height` encoded gains (see [`Self::encode`]).
    pub fn new(width: u32, height: u32, peak: f32, data: Vec<u16>) -> Result<Self> {
        if data.len() as u64 != width as u64 * height as u64 || data.is_empty() {
            return Err(Error::decode("HdrGain", format!("{} gains for {width}x{height}", data.len())));
        }
        Ok(Self { width, height, peak, data: Arc::new(data) })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn peak(&self) -> f32 {
        self.peak
    }

    pub fn data(&self) -> &[u16] {
        &self.data
    }

    pub fn memory_size(&self) -> usize {
        self.data.len() * 2
    }

    /// A gain (≥ 1) as stored.
    pub fn encode(gain: f32) -> u16 {
        let stops = if gain > 1.0 { gain.log2().min(MAX_STOPS) } else { 0.0 };
        (stops / MAX_STOPS * 65535.0 + 0.5) as u16
    }

    /// A stored gain.
    pub fn decode(v: u16) -> f32 {
        (v as f32 * (MAX_STOPS / 65535.0)).exp2()
    }
}

impl std::fmt::Debug for HdrGain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HdrGain")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("peak", &self.peak)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_that_fits_passes_unchanged_and_highlights_meet_the_peak() {
        let fits = ToneCurve::new(0.8, 1.0);
        assert!(!fits.compresses());
        assert_eq!(fits.apply([0.2, 0.5, 0.8]), [0.2, 0.5, 0.8]);
        // above the peak a colour is scaled as a whole: hue kept, nothing past 1
        assert_eq!(fits.apply([2.0, 1.0, 0.0]), [1.0, 0.5, 0.0]);

        let c = ToneCurve::new(8.0, 1.0);
        assert!(c.compresses());
        assert_eq!(c.map(0.3), 0.3, "below the knee");
        assert!((c.map(8.0) - 1.0).abs() < 1e-6, "the image's peak lands on the screen's");
        assert_eq!(c.map(100.0), 1.0, "beyond it clips");
        // smooth (slope 1) at the knee and rising all the way
        assert!((c.map(0.5 + 1e-3) - (0.5 + 1e-3)).abs() < 1e-5);
        let mut last = 0.0;
        for i in 0..=800 {
            let v = c.map(i as f32 / 100.0);
            assert!(v >= last, "monotonic at {i}");
            last = v;
        }
        // the hue survives: ratios between channels are kept
        let [r, g, b] = c.apply([4.0, 2.0, 1.0]);
        assert!((r / g - 2.0).abs() < 1e-5 && (g / b - 2.0).abs() < 1e-5 && r < 1.0);
        assert_eq!(c.apply([f32::NAN, -1.0, 0.25]), [0.0, 0.0, 0.25]);
    }

    #[test]
    fn the_gain_undoes_the_curve() {
        let c = ToneCurve::new(12.0, 1.0);
        for rgb in [[0.1, 0.2, 0.3], [1.0, 2.5, 4.0], [12.0, 6.0, 0.0], [30.0, 30.0, 30.0]] {
            let g = c.gain(rgb);
            let back = c.apply(rgb).map(|v| v * g);
            for (a, b) in back.iter().zip(rgb) {
                assert!((a - b).abs() <= b * 1e-5, "{rgb:?}: {back:?}");
            }
        }
        // stored in 16 bits to well under 0.1 %
        for g in [1.0f32, 1.001, 2.0, 37.5, 4000.0] {
            let back = HdrGain::decode(HdrGain::encode(g));
            assert!((back / g - 1.0).abs() < 2e-4, "{g} → {back}");
        }
        assert_eq!(HdrGain::encode(0.5), 0, "never darkens");
        assert_eq!(HdrGain::decode(u16::MAX), 65536.0);
    }

    #[test]
    fn an_hdr_screen_shows_more_of_the_highlights() {
        let sdr = ToneCurve::new(10.0, 1.0);
        let hdr = ToneCurve::new(10.0, 4.0);
        assert_eq!(hdr.map(1.5), 1.5, "below an HDR screen's knee");
        assert!(hdr.map(6.0) > sdr.map(6.0) * 3.0);
        assert!((hdr.map(10.0) - 4.0).abs() < 1e-5);
        assert!(!ToneCurve::new(3.0, 4.0).compresses(), "fits the HDR screen");
        assert_eq!(ToneCurve::new(f32::INFINITY, 1.0).map(1e9), 1.0);
    }

    #[test]
    fn the_peak_ignores_a_few_stray_pixels_and_transparent_ones() {
        let px = |v: f32, a: f32| [v, v * 0.5, 0.0, a];
        // 10 000 pixels: mostly mid grey, 1 % at 6.0, 0.05 % at 1000
        let mut img: Vec<[f32; 4]> = vec![px(0.18, 1.0); 10_000];
        img[..100].fill(px(6.0, 1.0));
        img[100..105].fill(px(1000.0, 1.0));
        let peak = hdr_peak(img.as_flattened());
        assert!((6.0..=6.0 * 2f32.powf(1.0 / 8.0)).contains(&peak), "{peak}");
        // invisible pixels do not count
        img[..100].fill(px(6.0, 0.0));
        assert_eq!(hdr_peak(img.as_flattened()), 1.0);
        assert_eq!(hdr_peak(&[0.5, 0.2, 0.1, 1.0]), 1.0, "an SDR image");
        assert_eq!(hdr_peak(&[]), 1.0);
        // brighter than the histogram reaches: its top
        assert_eq!(hdr_peak(&[1e30, 0.0, 0.0, 1.0]), 65536.0);
    }

    #[test]
    fn a_histogram_filled_in_parts_gives_the_same_peak() {
        let mut img: Vec<[f32; 4]> = vec![[0.18, 0.18, 0.18, 1.0]; 10_000];
        img[..100].fill([6.0, 3.0, 0.0, 1.0]);
        let (mut a, mut b) = (PeakHistogram::default(), PeakHistogram::default());
        for (i, p) in img.iter().enumerate() {
            let h = if i % 2 == 0 { &mut a } else { &mut b };
            h.add(p[0].max(p[1]).max(p[2]));
        }
        assert_eq!(a.merge(&b).peak(), hdr_peak(img.as_flattened()));
        assert_eq!(PeakHistogram::default().peak(), 1.0);
    }

    fn sequential_hdr_peak(samples: &[f32]) -> f32 {
        let mut h = PeakHistogram::default();
        for p in samples.as_chunks::<4>().0 {
            if p[3].is_nan() || p[3] <= 0.0 {
                continue;
            }
            h.add(p[0].max(p[1]).max(p[2]));
        }
        h.peak()
    }

    fn adverse_samples(pixels: usize) -> Vec<f32> {
        let mut data = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = match i % 29 {
                0 => [f32::NAN, f32::INFINITY, -1.0, 1.0],
                1 => [1000.0, 400.0, 50.0, 1.0],
                2 => [0.2, 0.3, 0.4, 1.0],
                3 => [8.0, 8.0, 8.0, f32::NAN],
                4 => [8.0, 8.0, 8.0, 0.0],
                5 => [8.0, 8.0, 8.0, -0.5],
                6 => [f32::NAN, f32::NAN, f32::NAN, 1.0],
                7 => [f32::INFINITY, 0.0, 1.0, f32::INFINITY],
                _ => [
                    ((i * 17) % 1000) as f32 / 41.0,
                    ((i * 31) % 1000) as f32 / 67.0,
                    ((i * 13) % 1000) as f32 / 103.0,
                    if i % 13 == 0 {
                        0.0
                    } else if i % 13 == 1 {
                        f32::NAN
                    } else {
                        1.0
                    },
                ],
            };
            data.extend_from_slice(&p);
        }
        data
    }

    fn peak_samples(pixels: usize) -> Vec<f32> {
        let mut data = Vec::with_capacity(pixels * 4);
        for i in 0..pixels {
            let p = match i % 10_000 {
                0 => [500.0, 10.0, 1.0, 1.0],
                1 => [f32::INFINITY, 0.0, 0.0, 1.0],
                2 => [f32::NAN, f32::NEG_INFINITY, -3.0, 1.0],
                3 => [1000.0, 1000.0, 1000.0, 0.0],
                _ => [
                    ((i * 7) % 64) as f32 / 8.0 + 0.5,
                    ((i * 11) % 32) as f32 / 8.0,
                    ((i * 5) % 16) as f32 / 8.0,
                    if i % 97 == 0 { f32::NAN } else { 1.0 },
                ],
            };
            data.extend_from_slice(&p);
        }
        data
    }

    #[test]
    fn parallel_hdr_peak_is_bit_identical_to_sequential() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let check = |name: &str, samples: &[f32]| {
            let seq = sequential_hdr_peak(samples);
            let par = pool.install(|| hdr_peak(samples));
            assert_eq!(par.to_bits(), seq.to_bits(), "{name}: parallel {par} vs sequential {seq}");
        };

        check("empty", &[]);
        check("single", &[1e30, 0.0, 0.0, 1.0]);
        check("sdr", &[0.5, 0.2, 0.1, 1.0]);
        for pixels in
            [1usize, 4, 33 * 17, crate::PARALLEL_PIXELS - 1, crate::PARALLEL_PIXELS, crate::PARALLEL_PIXELS + 1]
        {
            assert_eq!(pool.install(|| crate::split_across_threads(pixels)), pixels >= crate::PARALLEL_PIXELS);
            let adverse = adverse_samples(pixels);
            check(&format!("adverse {pixels}"), &adverse);
            let peaks = peak_samples(pixels);
            check(&format!("peaks {pixels}"), &peaks);
        }

        let invisible: Vec<f32> =
            (0..crate::PARALLEL_PIXELS + 5).flat_map(|i| [8.0, 8.0, 8.0, [f32::NAN, 0.0, -0.5][i % 3]]).collect();
        check("invisible", &invisible);
        assert_eq!(pool.install(|| hdr_peak(&invisible)).to_bits(), 1.0f32.to_bits());

        let sdr: Vec<f32> = (0..crate::PARALLEL_PIXELS + 5).flat_map(|_| [0.8, 0.7, 0.6, 1.0]).collect();
        check("sdr large", &sdr);
        assert_eq!(pool.install(|| hdr_peak(&sdr)).to_bits(), 1.0f32.to_bits());

        let hostile: Vec<f32> =
            (0..crate::PARALLEL_PIXELS + 5).flat_map(|_| [f32::INFINITY, f32::NAN, -1.0, 1.0]).collect();
        check("hostile", &hostile);
        assert_eq!(pool.install(|| hdr_peak(&hostile)), 65536.0);

        let peaks = peak_samples(100_000);
        assert!(pool.install(|| hdr_peak(&peaks)) > 1.0);
    }
}
