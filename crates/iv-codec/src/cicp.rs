//! Coding-independent code points (ITU-T H.273): what an image's numbers mean, as AVIF (the
//! `colr` `nclx` property, the AV1 sequence header) and PNG (`cICP`) state it — the colour
//! primaries, the transfer function and the YCbCr matrix — and HDR signals (PQ, HLG) turned into
//! the viewer's linear light.
//!
//! The viewer's linear light is scRGB-like: BT.709 / sRGB primaries, 1.0 = SDR (diffuse) white,
//! highlights above it (see `iv_core::ToneCurve`). HDR signals are absolute (PQ) or
//! display-referred (HLG), so a reference white ties them to it: 203 nits, the HDR reference
//! white of ITU-R BT.2408, is 1.0. PQ's 10 000-nit peak is then ≈ 49.26. HLG is shown as on
//! BT.2100's reference 1000-nit display (system gamma 1.2), whose 75 % signal is 203 nits as
//! BT.2408 has it: HLG 0.75 → ≈ 1.0 and 1.0 → ≈ 4.93.
//!
//! SDR images with wide-gamut primaries and no ICC profile get a profile made from their code
//! points ([`Cicp::sdr_icc`]), so the colour management that handles tagged photos converts them.

use std::sync::{Arc, OnceLock};

use iv_core::{Error, ImageBuf, PixelFormat, Result};
use rayon::prelude::*;

/// ITU-R BT.709 (and sRGB) primaries.
pub const PRIMARIES_BT709: u8 = 1;
/// Unspecified primaries, transfer or matrix.
pub const UNSPECIFIED: u8 = 2;
/// ITU-R BT.2020 / BT.2100 primaries.
pub const PRIMARIES_BT2020: u8 = 9;
/// SMPTE EG 432-1: Display P3 (P3 primaries, D65 white).
pub const PRIMARIES_DISPLAY_P3: u8 = 12;
/// IEC 61966-2-1 sRGB transfer.
pub const TRANSFER_SRGB: u8 = 13;
/// SMPTE ST 2084 perceptual quantizer (PQ).
pub const TRANSFER_PQ: u8 = 16;
/// ARIB STD-B67 hybrid log-gamma (HLG).
pub const TRANSFER_HLG: u8 = 18;
/// RGB (no YCbCr matrix), the only matrix a PNG may name.
pub const MATRIX_IDENTITY: u8 = 0;

/// Light, in nits, that is 1.0 in the viewer's linear light: BT.2408's HDR reference white.
pub const SDR_WHITE_NITS: f64 = 203.0;
/// Peak of the reference display HLG is shown as on (BT.2100: 1000 nits, system gamma 1.2).
pub const HLG_PEAK_NITS: f64 = 1000.0;

/// A colour description by code points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cicp {
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    /// Full range (0 to the largest code); narrow ("video", 16–235 at 8 bits) otherwise.
    pub full_range: bool,
}

impl Cicp {
    /// The four bytes of a PNG `cICP` chunk: primaries, transfer, matrix, full-range flag.
    pub fn from_png_chunk([primaries, transfer, matrix, full_range]: [u8; 4]) -> Self {
        Self { primaries, transfer, matrix, full_range: full_range != 0 }
    }

    /// The transfer is an HDR one (PQ or HLG): the image holds light above SDR white.
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer, TRANSFER_PQ | TRANSFER_HLG)
    }

    /// The primaries HDR pixels are taken to have: BT.2100's (BT.2020) when unspecified or
    /// unknown, as HDR video is mastered in them.
    fn hdr_primaries(&self) -> u8 {
        if chromaticities(self.primaries).is_some() && self.primaries != UNSPECIFIED {
            self.primaries
        } else {
            PRIMARIES_BT2020
        }
    }

    /// An ICC profile for an SDR image described only by these code points, when its primaries
    /// are not sRGB's: colour management then converts it to sRGB like a tagged image. `None`
    /// for HDR transfers, sRGB / unspecified primaries and unknown code points.
    ///
    /// The camera transfers (BT.709, BT.601, BT.2020: 1, 6, 14, 15) and unspecified ones are
    /// taken as sRGB, as the viewer shows such images today and as browsers come close to;
    /// gamma 2.2 (4), gamma 2.8 (5) and linear (8) are kept.
    pub fn sdr_icc(&self) -> Option<Arc<[u8]>> {
        use moxcms::{CicpColorPrimaries, CicpProfile, ColorProfile, MatrixCoefficients, TransferCharacteristics};
        if self.is_hdr() || matches!(self.primaries, PRIMARIES_BT709 | UNSPECIFIED) {
            return None;
        }
        chromaticities(self.primaries)?;
        let transfer = match self.transfer {
            4 | 5 | 8 => self.transfer,
            _ => TRANSFER_SRGB,
        };
        let cicp = CicpProfile {
            color_primaries: CicpColorPrimaries::try_from(self.primaries).ok()?,
            transfer_characteristics: TransferCharacteristics::try_from(transfer).ok()?,
            matrix_coefficients: MatrixCoefficients::try_from(MATRIX_IDENTITY).ok()?,
            full_range: true,
        };
        let mut profile = ColorProfile::new_from_cicp(cicp);
        // the colorants and curves say it all; a CICP tag would only repeat it
        profile.cicp = None;
        profile.encode().ok().map(Arc::from)
    }
}

// ---- transfer functions ----

const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

/// SMPTE ST 2084 EOTF: a PQ signal (0..1) as linear light, 1.0 = [`SDR_WHITE_NITS`].
pub fn pq_eotf(signal: f64) -> f64 {
    let e = signal.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    let nits = 10_000.0 * ((e - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * e)).powf(1.0 / PQ_M1);
    nits / SDR_WHITE_NITS
}

/// The inverse of [`pq_eotf`]: the PQ signal of linear light (1.0 = SDR white).
pub fn pq_inverse_eotf(light: f64) -> f64 {
    let y = (light * SDR_WHITE_NITS / 10_000.0).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 1.0 - 4.0 * HLG_A;
// 0.5 - a·ln(4a)
const HLG_C: f64 = 0.559_910_729_529_562_4;
/// System gamma of the [`HLG_PEAK_NITS`] reference display.
const HLG_GAMMA: f64 = 1.2;

/// ARIB STD-B67 / BT.2100 inverse OETF: an HLG signal (0..1) as relative scene light (0..1).
pub fn hlg_inverse_oetf(signal: f64) -> f64 {
    let e = signal.clamp(0.0, 1.0);
    if e <= 0.5 { e * e / 3.0 } else { (((e - HLG_C) / HLG_A).exp() + HLG_B) / 12.0 }
}

/// BT.2100 HLG OOTF on the reference display, as a factor: display light (1.0 = SDR white) is
/// scene light times this, for a pixel whose scene luminance is `scene_luma` (0..1).
pub fn hlg_ootf_factor(scene_luma: f64) -> f64 {
    if scene_luma <= 0.0 {
        return 0.0;
    }
    HLG_PEAK_NITS / SDR_WHITE_NITS * scene_luma.powf(HLG_GAMMA - 1.0)
}

/// HLG signal of a grey (equal channels) as linear display light, 1.0 = SDR white.
pub fn hlg_eotf_grey(signal: f64) -> f64 {
    let e = hlg_inverse_oetf(signal);
    e * hlg_ootf_factor(e)
}

// ---- primaries ----

const D65: (f64, f64) = (0.3127, 0.3290);
const ILLUMINANT_C: (f64, f64) = (0.310, 0.316);

/// Red, green, blue and white chromaticities (CIE 1931 xy) of H.273 primaries; `None` for
/// reserved and unspecified ones.
fn chromaticities(primaries: u8) -> Option<[(f64, f64); 4]> {
    Some(match primaries {
        1 => [(0.640, 0.330), (0.300, 0.600), (0.150, 0.060), D65],
        4 => [(0.67, 0.33), (0.21, 0.71), (0.14, 0.08), ILLUMINANT_C],
        5 => [(0.64, 0.33), (0.29, 0.60), (0.15, 0.06), D65],
        6 | 7 => [(0.630, 0.340), (0.310, 0.595), (0.155, 0.070), D65],
        8 => [(0.681, 0.319), (0.243, 0.692), (0.145, 0.049), ILLUMINANT_C],
        9 => [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046), D65],
        10 => [(1.0, 0.0), (0.0, 1.0), (0.0, 0.0), (1.0 / 3.0, 1.0 / 3.0)],
        11 => [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060), (0.314, 0.351)],
        12 => [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060), D65],
        22 => [(0.630, 0.340), (0.295, 0.605), (0.155, 0.077), D65],
        _ => return None,
    })
}

type M3 = [[f64; 3]; 3];

fn xyz((x, y): (f64, f64)) -> [f64; 3] {
    [x / y, 1.0, (1.0 - x - y) / y]
}

fn mul(a: &M3, b: &M3) -> M3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

fn mul_vec(a: &M3, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| (0..3).map(|k| a[i][k] * v[k]).sum())
}

fn inverse(m: &M3) -> Option<M3> {
    let c = |i: usize, j: usize| {
        let (i1, i2, j1, j2) = ((i + 1) % 3, (i + 2) % 3, (j + 1) % 3, (j + 2) % 3);
        m[i1][j1] * m[i2][j2] - m[i1][j2] * m[i2][j1]
    };
    let det: f64 = (0..3).map(|j| m[0][j] * c(0, j)).sum();
    if det.abs() < 1e-12 {
        return None;
    }
    // the adjugate is the transposed cofactor matrix
    Some(std::array::from_fn(|i| std::array::from_fn(|j| c(j, i) / det)))
}

/// Linear RGB of `c`'s primaries → CIE XYZ (in its own white).
fn rgb_to_xyz(c: &[(f64, f64); 4]) -> Option<M3> {
    let [r, g, b] = [xyz(c[0]), xyz(c[1]), xyz(c[2])];
    let p: M3 = std::array::from_fn(|i| [r[i], g[i], b[i]]);
    let s = mul_vec(&inverse(&p)?, xyz(c[3]));
    Some(std::array::from_fn(|i| std::array::from_fn(|j| p[i][j] * s[j])))
}

/// Bradford chromatic adaptation from white `from` to white `to`.
fn bradford(from: (f64, f64), to: (f64, f64)) -> Option<M3> {
    const B: M3 = [[0.8951, 0.2664, -0.1614], [-0.7502, 1.7135, 0.0367], [0.0389, -0.0685, 1.0296]];
    let (s, d) = (mul_vec(&B, xyz(from)), mul_vec(&B, xyz(to)));
    let scale: M3 = std::array::from_fn(|i| std::array::from_fn(|j| if i == j { d[i] / s[i] } else { 0.0 }));
    Some(mul(&inverse(&B)?, &mul(&scale, &B)))
}

/// Linear RGB in `primaries` → linear BT.709 / sRGB RGB (D65), white adapted by Bradford when
/// the primaries have another white. `None` for unknown primaries.
pub fn to_bt709(primaries: u8) -> Option<[[f32; 3]; 3]> {
    let src = chromaticities(primaries)?;
    let dst = chromaticities(PRIMARIES_BT709)?;
    let mut m = mul(&inverse(&rgb_to_xyz(&dst)?)?, &rgb_to_xyz(&src)?);
    if src[3] != D65 {
        m = mul(&inverse(&rgb_to_xyz(&dst)?)?, &mul(&bradford(src[3], D65)?, &rgb_to_xyz(&src)?));
    }
    Some(m.map(|row| row.map(|v| v as f32)))
}

/// Luminance of linear RGB in `primaries`: the Y row of their RGB → XYZ matrix (for BT.2020,
/// BT.2100's 0.2627, 0.6780, 0.0593).
pub fn luma_coefficients(primaries: u8) -> Option<[f64; 3]> {
    Some(rgb_to_xyz(&chromaticities(primaries)?)?[1])
}

// ---- pixels ----

/// Transfer LUTs (`PQ`/`HLG`, full/narrow range, 8/16-bit) built once per process instead of
/// rebuilding 256 or 65,536 `powf` entries on every decode. Indexed by
/// `(bits == 16) << 2 | full_range << 1 | hlg`.
fn transfer_lut(bits: u32, full_range: bool, hlg: bool) -> &'static [f32] {
    static LUTS: [OnceLock<Vec<f32>>; 8] = [const { OnceLock::new() }; 8];
    let index = ((bits == 16) as usize) << 2 | (full_range as usize) << 1 | (hlg as usize);
    LUTS[index].get_or_init(|| {
        let max_code = ((1u32 << bits) - 1) as f64;
        (0..=max_code as u32)
            .map(|code| {
                let e = if full_range {
                    code as f64 / max_code
                } else {
                    let unit = f64::from(1u32 << (bits - 8));
                    (code as f64 - 16.0 * unit) / (219.0 * unit)
                };
                (if hlg { hlg_inverse_oetf(e) } else { pq_eotf(e) }) as f32
            })
            .collect()
    })
}

/// HDR pixels (`img`: 8- or 16-bit RGBA holding the non-linear R'G'B' signal `cicp` describes,
/// straight alpha) as linear light in BT.709 primaries, 1.0 = SDR white
/// ([`PixelFormat::RgbaF32`]). Narrow-range samples are expanded first. Fails for SDR transfers
/// and float input.
pub fn to_scrgb(img: &ImageBuf, cicp: Cicp) -> Result<ImageBuf> {
    if !cicp.is_hdr() {
        return Err(Error::decode("cicp", format!("transfer {} is not HDR", cicp.transfer)));
    }
    let bits = match img.format() {
        PixelFormat::Rgba8 => 8u32,
        PixelFormat::Rgba16 => 16u32,
        PixelFormat::RgbaF32 => return Err(Error::decode("cicp", "float pixels are linear already")),
    };
    let primaries = cicp.hdr_primaries();
    let matrix = to_bt709(primaries).filter(|_| primaries != PRIMARIES_BT709);
    let hlg = cicp.transfer == TRANSFER_HLG;
    let luma = luma_coefficients(primaries).unwrap_or([0.2627, 0.6780, 0.0593]).map(|v| v as f32);
    // one table entry per code: PQ to display light, HLG to scene light (its OOTF needs the
    // pixel's luminance, so it is applied per pixel)
    let lut = transfer_lut(bits, cicp.full_range, hlg);
    let max_alpha = ((1u32 << bits) - 1) as f32;
    let convert = |rgb: [f32; 3], a: f32, out: &mut [f32; 4]| {
        let mut lin = rgb;
        if hlg {
            let ys = luma[0] * lin[0] + luma[1] * lin[1] + luma[2] * lin[2];
            let k = hlg_ootf_factor(f64::from(ys)) as f32;
            lin = lin.map(|c| c * k);
        }
        if let Some(m) = &matrix {
            lin = std::array::from_fn(|i| m[i][0] * lin[0] + m[i][1] * lin[1] + m[i][2] * lin[2]);
        }
        *out = [lin[0], lin[1], lin[2], a / max_alpha];
    };
    const CHUNK: usize = 16 * 1024;
    ImageBuf::with_samples::<f32>(img.width(), img.height(), PixelFormat::RgbaF32, |out| match img.format() {
        PixelFormat::Rgba16 => {
            let src: &[u16] = bytemuck::cast_slice(img.data());
            out.par_chunks_mut(CHUNK * 4).zip(src.par_chunks(CHUNK * 4)).for_each(|(o, s)| {
                for (o, p) in o.as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0) {
                    let rgb = [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]];
                    convert(rgb, f32::from(p[3]), o);
                }
            })
        }
        _ => out.par_chunks_mut(CHUNK * 4).zip(img.data().par_chunks(CHUNK * 4)).for_each(|(o, s)| {
            for (o, p) in o.as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0) {
                let rgb = [lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]];
                convert(rgb, f32::from(p[3]), o);
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn pq_reference_points() {
        assert_eq!(pq_eotf(0.0), 0.0);
        // 203 nits, BT.2408's reference white, is PQ 0.5807 (58 %)
        assert!(close(pq_inverse_eotf(1.0), 0.580_69, 1e-4), "{}", pq_inverse_eotf(1.0));
        assert!(close(pq_eotf(0.580_69), 1.0, 1e-3), "{}", pq_eotf(0.580_69));
        // 10 000 nits
        assert!(close(pq_eotf(1.0), 10_000.0 / 203.0, 1e-6));
        assert!(close(pq_eotf(1.0), 49.26, 0.01));
        // 100 nits is PQ 0.5081, 1000 nits 0.7518 (BT.2100 / ST 2084 tables)
        assert!(close(pq_eotf(0.508_08) * 203.0, 100.0, 0.1));
        assert!(close(pq_eotf(0.751_83) * 203.0, 1000.0, 1.0));
        for v in [0.0, 0.01, 0.5, 1.0, 7.5, 49.0] {
            assert!(close(pq_eotf(pq_inverse_eotf(v)), v, v * 1e-9 + 1e-12), "{v}");
        }
        // out of range signals clamp
        assert_eq!(pq_eotf(-1.0), 0.0);
        assert_eq!(pq_eotf(2.0), pq_eotf(1.0));
    }

    #[test]
    fn hlg_reference_points() {
        assert_eq!(hlg_inverse_oetf(0.0), 0.0);
        // the curve's two pieces meet at 0.5 (scene 1/12)
        assert!(close(hlg_inverse_oetf(0.5), 1.0 / 12.0, 1e-9));
        assert!(close(hlg_inverse_oetf(0.5 + 1e-9), 1.0 / 12.0, 1e-7));
        assert!(close(hlg_inverse_oetf(1.0), 1.0, 1e-6));
        // BT.2408: 75 % HLG is 203 nits on the 1000-nit reference display
        assert!(close(hlg_eotf_grey(0.75), 1.0, 0.01), "{}", hlg_eotf_grey(0.75));
        // and the full signal its peak, ~4.93x SDR white
        assert!(close(hlg_eotf_grey(1.0), 1000.0 / 203.0, 1e-3), "{}", hlg_eotf_grey(1.0));
        assert!(hlg_eotf_grey(1.0) > 1.0);
        let mut last = 0.0;
        for i in 0..=100 {
            let v = hlg_eotf_grey(i as f64 / 100.0);
            assert!(v >= last);
            last = v;
        }
    }

    #[test]
    fn primaries_matrices_match_the_published_ones() {
        let m = to_bt709(PRIMARIES_BT2020).unwrap();
        // ITU-R BT.2087 (BT.2020 → BT.709, linear)
        let want = [[1.6605, -0.5876, -0.0728], [-0.1246, 1.1329, -0.0083], [-0.0182, -0.1006, 1.1187]];
        for (row, want) in m.iter().zip(want) {
            for (v, w) in row.iter().zip(want) {
                assert!(close(f64::from(*v), w, 2e-4), "{m:?}");
            }
        }
        let m = to_bt709(PRIMARIES_DISPLAY_P3).unwrap();
        let want = [[1.2249, -0.2249, 0.0], [-0.0421, 1.0421, 0.0], [-0.0196, -0.0786, 1.0983]];
        for (row, want) in m.iter().zip(want) {
            for (v, w) in row.iter().zip(want) {
                assert!(close(f64::from(*v), w, 2e-4), "{m:?}");
            }
        }
        // white stays white, the identity is the identity
        for p in [1, 4, 5, 6, 8, 9, 11, 12, 22] {
            let m = to_bt709(p).unwrap();
            for row in m {
                assert!(close(f64::from(row.iter().sum::<f32>()), 1.0, 1e-4), "{p}: {m:?}");
            }
        }
        let id = to_bt709(PRIMARIES_BT709).unwrap();
        for (i, row) in id.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                assert!(close(f64::from(*v), if i == j { 1.0 } else { 0.0 }, 1e-6));
            }
        }
        assert_eq!(to_bt709(UNSPECIFIED), None);
        assert_eq!(to_bt709(3), None);
        let y = luma_coefficients(PRIMARIES_BT2020).unwrap();
        for (v, w) in y.iter().zip([0.2627, 0.6780, 0.0593]) {
            assert!(close(*v, w, 1e-4), "{y:?}");
        }
    }

    fn rgba16(px: &[[u16; 4]]) -> ImageBuf {
        ImageBuf::with_samples::<u16>(px.len() as u32, 1, PixelFormat::Rgba16, |s| s.copy_from_slice(px.as_flattened()))
            .unwrap()
    }

    fn floats(img: &ImageBuf) -> Vec<[f32; 4]> {
        bytemuck::cast_slice::<u8, f32>(img.data()).as_chunks::<4>().0.to_vec()
    }

    #[test]
    fn pq_pixels_become_linear_bt709_light() {
        let code = |light: f64| (pq_inverse_eotf(light) * 65535.0).round() as u16;
        let white = code(1.0);
        let img = rgba16(&[
            [white, white, white, 65535],
            [code(8.0), code(8.0), code(8.0), 32768],
            [code(1.0), 0, 0, 65535],
            [0, 0, 0, 0],
        ]);
        let pq = Cicp { primaries: PRIMARIES_BT2020, transfer: TRANSFER_PQ, matrix: 0, full_range: true };
        let out = floats(&to_scrgb(&img, pq).unwrap());
        for c in 0..3 {
            assert!(close(f64::from(out[0][c]), 1.0, 2e-3), "{:?}", out[0]);
            assert!(close(f64::from(out[1][c]), 8.0, 0.02), "{:?}", out[1]);
        }
        assert_eq!(out[0][3], 1.0);
        assert!(close(f64::from(out[1][3]), 0.5, 1e-4));
        // BT.2020 red is outside BT.709: more than red, negative green and blue
        assert!(out[2][0] > 1.6 && out[2][1] < -0.1 && out[2][2] < 0.0, "{:?}", out[2]);
        assert_eq!(out[3], [0.0; 4]);
        // narrow range: code 940 (10-bit) / 60160 (16-bit) is the full signal
        let narrow = Cicp { full_range: false, ..pq };
        let img = rgba16(&[[60160, 60160, 60160, 65535], [4096, 4096, 4096, 65535]]);
        let out = floats(&to_scrgb(&img, narrow).unwrap());
        assert!(close(f64::from(out[0][0]), pq_eotf(1.0), 1e-3), "{:?}", out[0]);
        assert_eq!(out[1][0], 0.0);
        // SDR transfers and float pixels are not this function's
        assert!(to_scrgb(&img, Cicp { transfer: TRANSFER_SRGB, ..pq }).is_err());
    }

    #[test]
    fn hlg_pixels_go_through_the_reference_display() {
        let img = ImageBuf::new(2, 1, PixelFormat::Rgba8, vec![191, 191, 191, 255, 255, 255, 255, 255]).unwrap();
        let hlg = Cicp { primaries: PRIMARIES_BT2020, transfer: TRANSFER_HLG, matrix: 9, full_range: true };
        let out = floats(&to_scrgb(&img, hlg).unwrap());
        // 191/255 ≈ 0.749: SDR white; 255 the 1000-nit peak
        assert!(close(f64::from(out[0][0]), 1.0, 0.01), "{:?}", out[0]);
        assert!(close(f64::from(out[1][1]), 1000.0 / 203.0, 0.01), "{:?}", out[1]);
        // unspecified primaries are BT.2020's
        let unspec = floats(&to_scrgb(&img, Cicp { primaries: UNSPECIFIED, ..hlg }).unwrap());
        assert_eq!(unspec, out);
    }

    #[test]
    fn only_wide_gamut_sdr_gets_a_profile() {
        let p3 = Cicp { primaries: PRIMARIES_DISPLAY_P3, transfer: TRANSFER_SRGB, matrix: 0, full_range: true };
        let icc = p3.sdr_icc().expect("Display P3");
        let profile = moxcms::ColorProfile::new_from_slice(&icc).unwrap();
        assert_eq!(profile.color_space, moxcms::DataColorSpace::Rgb);
        assert!(Cicp { primaries: PRIMARIES_BT2020, transfer: 14, ..p3 }.sdr_icc().is_some());
        assert_eq!(Cicp { primaries: PRIMARIES_BT709, ..p3 }.sdr_icc(), None);
        assert_eq!(Cicp { primaries: UNSPECIFIED, ..p3 }.sdr_icc(), None);
        assert_eq!(Cicp { transfer: TRANSFER_PQ, ..p3 }.sdr_icc(), None);
        assert_eq!(Cicp { primaries: 200, ..p3 }.sdr_icc(), None);
    }

    fn test_image(w: u32, h: u32, format: PixelFormat) -> ImageBuf {
        let n = (w as usize) * (h as usize);
        match format {
            PixelFormat::Rgba8 => {
                let mut data = Vec::with_capacity(n * 4);
                let mut s = 0x1234_5678u32;
                for _ in 0..n {
                    s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    data.extend_from_slice(&[(s >> 24) as u8, (s >> 16) as u8, (s >> 8) as u8, (s & 255) as u8]);
                }
                ImageBuf::new(w, h, format, data).unwrap()
            }
            PixelFormat::Rgba16 => ImageBuf::with_samples::<u16>(w, h, format, |out| {
                let mut s = 0x243f_6a88_85a3_08d3u64;
                for p in out.as_chunks_mut::<4>().0 {
                    s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    p[0] = (s >> 48) as u16;
                    p[1] = (s >> 32) as u16;
                    p[2] = (s >> 16) as u16;
                    p[3] = s as u16;
                }
            })
            .unwrap(),
            PixelFormat::RgbaF32 => panic!("not a test format"),
        }
    }

    /// The old sequential per-decode implementation: builds its own LUT and walks pixels in order.
    fn reference_scrgb(img: &ImageBuf, cicp: Cicp) -> ImageBuf {
        let bits = match img.format() {
            PixelFormat::Rgba8 => 8u32,
            PixelFormat::Rgba16 => 16u32,
            PixelFormat::RgbaF32 => unreachable!(),
        };
        let primaries = cicp.hdr_primaries();
        let matrix = to_bt709(primaries).filter(|_| primaries != PRIMARIES_BT709);
        let hlg = cicp.transfer == TRANSFER_HLG;
        let luma = luma_coefficients(primaries).unwrap_or([0.2627, 0.6780, 0.0593]).map(|v| v as f32);
        let max_code = ((1u32 << bits) - 1) as f64;
        let lut: Vec<f32> = (0..=max_code as u32)
            .map(|code| {
                let e = if cicp.full_range {
                    code as f64 / max_code
                } else {
                    let unit = f64::from(1u32 << (bits - 8));
                    (code as f64 - 16.0 * unit) / (219.0 * unit)
                };
                (if hlg { hlg_inverse_oetf(e) } else { pq_eotf(e) }) as f32
            })
            .collect();
        let max_alpha = max_code as f32;
        let convert = |rgb: [f32; 3], a: f32| {
            let mut lin = rgb;
            if hlg {
                let ys = luma[0] * lin[0] + luma[1] * lin[1] + luma[2] * lin[2];
                let k = hlg_ootf_factor(f64::from(ys)) as f32;
                lin = lin.map(|c| c * k);
            }
            if let Some(m) = &matrix {
                lin = std::array::from_fn(|i| m[i][0] * lin[0] + m[i][1] * lin[1] + m[i][2] * lin[2]);
            }
            [lin[0], lin[1], lin[2], a / max_alpha]
        };
        ImageBuf::with_samples::<f32>(img.width(), img.height(), PixelFormat::RgbaF32, |out| match img.format() {
            PixelFormat::Rgba16 => {
                let src: &[u16] = bytemuck::cast_slice(img.data());
                for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    *o = convert([lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]], f32::from(p[3]));
                }
            }
            _ => {
                for (o, p) in out.as_chunks_mut::<4>().0.iter_mut().zip(img.data().as_chunks::<4>().0) {
                    *o = convert([lut[p[0] as usize], lut[p[1] as usize], lut[p[2] as usize]], f32::from(p[3]));
                }
            }
        })
        .unwrap()
    }

    #[test]
    fn cached_transfer_luts_match_the_direct_formula() {
        for bits in [8u32, 16u32] {
            for full_range in [true, false] {
                for hlg in [false, true] {
                    let lut = transfer_lut(bits, full_range, hlg);
                    let max_code = ((1u32 << bits) - 1) as f64;
                    assert_eq!(lut.len(), max_code as usize + 1);
                    let expected = |code: u32| -> f32 {
                        let e = if full_range {
                            code as f64 / max_code
                        } else {
                            let unit = f64::from(1u32 << (bits - 8));
                            (code as f64 - 16.0 * unit) / (219.0 * unit)
                        };
                        (if hlg { hlg_inverse_oetf(e) } else { pq_eotf(e) }) as f32
                    };
                    let codes: Vec<u32> = if bits == 8 {
                        (0..=255).collect()
                    } else {
                        vec![0, 1, 15, 16, 235, 255, 4095, 4096, 60160, 60161, 65534, 65535]
                    };
                    for code in codes {
                        let got = lut[code as usize].to_bits();
                        assert_eq!(
                            got,
                            expected(code).to_bits(),
                            "bits={bits} full={full_range} hlg={hlg} code={code}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn scrgb_output_is_bit_exact_across_cold_warm_and_thread_counts() {
        let pool1 = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let pool2 = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let sizes = [(1, 1), (33, 17), (1, 100_000), (256, 256), (513, 513)];
        for (w, h) in sizes {
            for format in [PixelFormat::Rgba8, PixelFormat::Rgba16] {
                let img = test_image(w, h, format);
                for transfer in [TRANSFER_PQ, TRANSFER_HLG] {
                    for full_range in [true, false] {
                        let cicp = Cicp { primaries: PRIMARIES_BT2020, transfer, matrix: 0, full_range };
                        let expected = reference_scrgb(&img, cicp);
                        let first = to_scrgb(&img, cicp).unwrap();
                        let warm = to_scrgb(&img, cicp).unwrap();
                        assert_eq!(
                            first.data(),
                            expected.data(),
                            "{w}x{h} {format:?} transfer={transfer} full={full_range}"
                        );
                        assert_eq!(warm.data(), expected.data(), "warm {w}x{h} {format:?}");
                        let one = pool1.install(|| to_scrgb(&img, cicp).unwrap());
                        let two = pool2.install(|| to_scrgb(&img, cicp).unwrap());
                        assert_eq!(one.data(), expected.data(), "1 thread {w}x{h} {format:?}");
                        assert_eq!(two.data(), expected.data(), "2 threads {w}x{h} {format:?}");
                    }
                }
            }
        }
    }
}
