//! Colour management: pixels decoded with an embedded RGB ICC profile (Display P3, Adobe RGB,
//! ProPhoto …) are converted to sRGB, so a wide-gamut photo does not look washed out on an sRGB
//! display. Done once after decoding, so the cache holds display-ready pixels.
//!
//! The viewer can instead target the monitor's own profile ([`DisplayProfile`], [`to_display`]):
//! pixels then go from the file's profile (sRGB when it has none) straight to the monitor's
//! colour space, so a Display P3 photo keeps its full gamut on a Display P3 monitor and an sRGB
//! photo is not oversaturated on a wide-gamut one. That is for the screen only: saving and
//! converting never see a monitor profile ([`to_srgb`], [`image_to_srgb`]).

use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use iv_core::{ImageBuf, PixelFormat};
use moxcms::{ColorProfile, DataColorSpace, Layout, Transform8BitExecutor, Transform16BitExecutor, TransformOptions};
use rayon::prelude::*;

use crate::decoder::Decoded;

/// SHA-256 of the standard Windows `sRGB Color Space Profile.icm` (3144 bytes).
const WINDOWS_SRGB_LEN: usize = 3144;
const WINDOWS_SRGB_SHA256: [u8; 32] = [
    0x2b, 0x3a, 0xa1, 0x64, 0x57, 0x79, 0xa9, 0xe6, 0x34, 0x74, 0x4f, 0xaf, 0x9b, 0x01, 0xe9, 0x10, 0x2b, 0x0c, 0x9b,
    0x88, 0xfd, 0x6d, 0xec, 0xed, 0x79, 0x34, 0xdf, 0x86, 0xb9, 0x49, 0xaf, 0x7e,
];
/// SHA-256 of `moxcms::ColorProfile::new_srgb().encode()` with its colour-neutral creation-time
/// field (header bytes 24..36, which `encode()` stamps with the current time) zeroed.
const MOXCMS_SRGB_LEN: usize = 616;
const MOXCMS_SRGB_SHA256: [u8; 32] = [
    0x3a, 0x9d, 0xfa, 0xaf, 0xf0, 0xd8, 0xa8, 0xc4, 0xa8, 0x38, 0xd1, 0xc4, 0xff, 0xa3, 0x11, 0x0c, 0x91, 0xb3, 0xd4,
    0x08, 0xc0, 0xe6, 0xb6, 0xd9, 0xf2, 0x52, 0xba, 0xbd, 0x83, 0x80, 0x47, 0x52,
];

/// A compact SHA-256 (FIPS 180-4) used to recognise exact standard sRGB profiles by their
/// length and 256-bit digest, so no profile bytes are embedded and collisions are not a concern.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h = [
            h[0].wrapping_add(a),
            h[1].wrapping_add(b),
            h[2].wrapping_add(c),
            h[3].wrapping_add(d),
            h[4].wrapping_add(e),
            h[5].wrapping_add(f),
            h[6].wrapping_add(g),
            h[7].wrapping_add(hh),
        ];
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// Exact standard IEC 61966-2.1 sRGB profiles (Windows' and `moxcms`'s) skip parsing and the
/// identity probe: they are known to be a no-op conversion to sRGB. Any other bytes — including a
/// one-byte edit — fall through to `moxcms`.
fn is_exact_srgb_icc(icc: &[u8]) -> bool {
    match icc.len() {
        WINDOWS_SRGB_LEN => sha256(icc) == WINDOWS_SRGB_SHA256,
        MOXCMS_SRGB_LEN => {
            // `moxcms::encode` writes the current time into the header; it does not affect colour.
            let mut normalized = [0u8; MOXCMS_SRGB_LEN];
            normalized.copy_from_slice(icc);
            normalized[24..36].fill(0);
            sha256(&normalized) == MOXCMS_SRGB_SHA256
        }
        _ => false,
    }
}

/// Why a profile was not applied.
#[derive(Debug, PartialEq, Eq)]
pub enum Skipped {
    NoProfile,
    /// Grey or CMYK profiles describe data the decoders have already expanded to RGB.
    NotRgb,
    /// Float (HDR) pixels are handled by tone mapping, not ICC.
    FloatPixels,
    Unreadable(String),
}

/// 5 × 5 × 5 RGB samples across the cube, opaque.
fn probe_colours() -> Vec<u8> {
    let levels = [0u8, 64, 128, 192, 255];
    let mut v = Vec::with_capacity(125 * 4);
    for r in levels {
        for g in levels {
            for b in levels {
                v.extend_from_slice(&[r, g, b, 255]);
            }
        }
    }
    v
}

/// Whether `src → dst` leaves every probe colour within ±1: an sRGB-tagged image (the common
/// case for cameras) then skips the full-image pass (13 ms at 9 MP).
fn is_identity(src: &ColorProfile, dst: &ColorProfile) -> bool {
    let Ok(t) = src.create_transform_8bit(Layout::Rgba, dst, Layout::Rgba, TransformOptions::default()) else {
        return false;
    };
    let input = probe_colours();
    let mut out = vec![0u8; input.len()];
    t.transform(&input, &mut out).is_ok() && input.iter().zip(&out).all(|(a, b)| (*a as i32 - *b as i32).abs() <= 1)
}

/// Pixels from which parallel conversion pays for rayon's scheduling.
const PARALLEL_PIXELS: usize = 64 * 1024;

/// Runs `transform` over `input` → `output` in pixel-aligned chunks when the image is large enough
/// and more than one thread is available. Each pixel is independent, so the result is bit-exact
/// with the single call; small images and one-thread pools keep the plain sequential call.
fn transform_chunks<T: Copy + Default + Send + Sync>(
    input: &[T],
    output: &mut [T],
    transform: impl Fn(&[T], &mut [T]) -> Result<(), String> + Sync,
) -> Result<(), String> {
    let pixels = input.len() / 4;
    let threads = rayon::current_num_threads();
    if pixels < PARALLEL_PIXELS || threads <= 1 {
        return transform(input, output);
    }
    // A multiple of 16K pixels (even, SIMD-aligned) keeps vector pairing aligned as in one pass.
    let chunk_pixels = (pixels / (threads * 4)).max(16 * 1024);
    let chunk = chunk_pixels * 4;
    input.par_chunks(chunk).zip(output.par_chunks_mut(chunk)).try_for_each(|(i, o)| transform(i, o))
}

fn convert8(t: &Transform8BitExecutor, img: &ImageBuf) -> Result<ImageBuf, String> {
    let mut out = vec![0u8; img.data().len()];
    transform_chunks(img.data(), &mut out, |i, o| t.transform(i, o).map_err(|e| e.to_string()))?;
    ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, out).map_err(|e| e.to_string())
}

fn convert16(t: &Transform16BitExecutor, img: &ImageBuf) -> Result<ImageBuf, String> {
    let input: &[u16] = bytemuck::cast_slice(img.data());
    let mut result = Ok(());
    let out = ImageBuf::with_samples::<u16>(img.width(), img.height(), PixelFormat::Rgba16, |out| {
        result = transform_chunks(input, out, |i, o| t.transform(i, o).map_err(|e| e.to_string()));
    })
    .map_err(|e| e.to_string())?;
    result.map(|()| out)
}

/// A cached conversion resolution keyed by the exact source and destination ICC bytes and depth.
const CACHE_CAPACITY: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    U8,
    U16,
}

#[derive(Clone)]
enum Outcome {
    Identity,
    Convert8(Arc<Transform8BitExecutor>),
    Convert16(Arc<Transform16BitExecutor>),
    NotRgb,
    Unreadable(String),
    TransformFailed(String),
}

struct CacheEntry {
    /// Exact ICC bytes; `None` means the built-in sRGB profile.
    src: Option<Vec<u8>>,
    /// Exact ICC bytes; `None` means the sRGB target.
    dst: Option<Vec<u8>>,
    depth: Depth,
    outcome: Outcome,
}

#[derive(Default)]
struct TransformCache {
    entries: Vec<CacheEntry>,
}

impl TransformCache {
    fn get(&self, src: Option<&[u8]>, dst: Option<&[u8]>, depth: Depth) -> Option<Outcome> {
        self.entries
            .iter()
            .find(|e| e.depth == depth && e.src.as_deref() == src && e.dst.as_deref() == dst)
            .map(|e| e.outcome.clone())
    }

    fn insert(&mut self, src: Option<&[u8]>, dst: Option<&[u8]>, depth: Depth, outcome: Outcome) {
        if self.entries.len() >= CACHE_CAPACITY {
            self.entries.remove(0);
        }
        self.entries.push(CacheEntry { src: src.map(<[u8]>::to_vec), dst: dst.map(<[u8]>::to_vec), depth, outcome });
    }
}

static TRANSFORM_CACHE: OnceLock<Mutex<TransformCache>> = OnceLock::new();

fn transform_cache() -> &'static Mutex<TransformCache> {
    TRANSFORM_CACHE.get_or_init(|| Mutex::new(TransformCache::default()))
}

fn compute_outcome(src: Option<&[u8]>, dst: Option<&[u8]>, depth: Depth) -> Outcome {
    let src_profile = match src {
        None => ColorProfile::new_srgb(),
        Some(icc) => match ColorProfile::new_from_slice(icc) {
            Ok(p) => p,
            Err(e) => return Outcome::Unreadable(e.to_string()),
        },
    };
    if src_profile.color_space != DataColorSpace::Rgb {
        return Outcome::NotRgb;
    }
    let dst_profile = match dst {
        None => ColorProfile::new_srgb(),
        Some(icc) => match ColorProfile::new_from_slice(icc) {
            Ok(p) => p,
            Err(e) => return Outcome::Unreadable(e.to_string()),
        },
    };
    if is_identity(&src_profile, &dst_profile) {
        return Outcome::Identity;
    }
    let opts = TransformOptions::default();
    match depth {
        Depth::U8 => match src_profile.create_transform_8bit(Layout::Rgba, &dst_profile, Layout::Rgba, opts) {
            Ok(t) => Outcome::Convert8(t),
            Err(e) => Outcome::TransformFailed(e.to_string()),
        },
        Depth::U16 => match src_profile.create_transform_16bit(Layout::Rgba, &dst_profile, Layout::Rgba, opts) {
            Ok(t) => Outcome::Convert16(t),
            Err(e) => Outcome::TransformFailed(e.to_string()),
        },
    }
}

fn resolve(src: Option<&[u8]>, dst: Option<&[u8]>, depth: Depth) -> Outcome {
    {
        let cache = transform_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(outcome) = cache.get(src, dst, depth) {
            return outcome;
        }
    }
    let outcome = compute_outcome(src, dst, depth);
    let mut cache = transform_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cache.get(src, dst, depth) {
        return hit;
    }
    cache.insert(src, dst, depth, outcome.clone());
    outcome
}

fn apply_outcome(img: &ImageBuf, outcome: &Outcome) -> Result<ImageBuf, String> {
    match (img.format(), outcome) {
        (PixelFormat::Rgba8, Outcome::Convert8(t)) => convert8(t.as_ref(), img),
        (PixelFormat::Rgba16, Outcome::Convert16(t)) => convert16(t.as_ref(), img),
        (PixelFormat::RgbaF32, _) => Err("float".into()),
        _ => Err("colour transform does not match pixel format".into()),
    }
}

/// A resolved conversion for a decoded image's format and depth.
fn depth_for(format: PixelFormat) -> Result<Depth, Skipped> {
    match format {
        PixelFormat::Rgba8 => Ok(Depth::U8),
        PixelFormat::Rgba16 => Ok(Depth::U16),
        PixelFormat::RgbaF32 => Err(Skipped::FloatPixels),
    }
}

fn outcome_error(outcome: &Outcome) -> Option<Skipped> {
    match outcome {
        Outcome::NotRgb => Some(Skipped::NotRgb),
        Outcome::Unreadable(e) | Outcome::TransformFailed(e) => Some(Skipped::Unreadable(e.clone())),
        _ => None,
    }
}

/// Lenient source resolution for display paths: an ICC profile that is unreadable or not RGB is
/// taken as sRGB, matching the old `source_profile` fallback; a transform that cannot be built for
/// a usable profile is reported as an error instead.
fn resolve_lenient(src_icc: Option<&[u8]>, dst_icc: Option<&[u8]>, depth: Depth) -> Outcome {
    let Some(icc) = src_icc else { return resolve(None, dst_icc, depth) };
    let outcome = resolve(Some(icc), dst_icc, depth);
    match outcome {
        Outcome::NotRgb | Outcome::Unreadable(_) => resolve(None, dst_icc, depth),
        other => other,
    }
}

/// The colour space of a monitor, from its ICC profile: what [`to_display`] converts pixels to.
#[derive(Clone)]
pub struct DisplayProfile {
    icc: Vec<u8>,
    srgb: bool,
}

#[derive(Default)]
struct DisplayCache {
    entries: Vec<(Vec<u8>, Option<bool>)>,
}

static DISPLAY_CACHE: OnceLock<Mutex<DisplayCache>> = OnceLock::new();

fn display_cache() -> &'static Mutex<DisplayCache> {
    DISPLAY_CACHE.get_or_init(|| Mutex::new(DisplayCache::default()))
}

fn compute_display(icc: &[u8]) -> Option<bool> {
    let profile = ColorProfile::new_from_slice(icc).ok()?;
    if profile.color_space != DataColorSpace::Rgb {
        return None;
    }
    let srgb = ColorProfile::new_srgb();
    // a profile moxcms cannot convert into (no usable curves or LUTs) is no target at all
    srgb.create_transform_8bit(Layout::Rgba, &profile, Layout::Rgba, TransformOptions::default()).ok()?;
    Some(is_identity(&srgb, &profile))
}

/// `Some(is_srgb)` for a usable profile, `None` for an unusable one, cached by exact ICC bytes.
fn display_verdict(icc: &[u8]) -> Option<bool> {
    {
        let cache = display_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, verdict)) = cache.entries.iter().find(|(k, _)| k.as_slice() == icc) {
            return *verdict;
        }
    }
    let verdict = compute_display(icc);
    let mut cache = display_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, existing)) = cache.entries.iter().find(|(k, _)| k.as_slice() == icc) {
        return *existing;
    }
    if cache.entries.len() >= CACHE_CAPACITY {
        cache.entries.remove(0);
    }
    cache.entries.push((icc.to_vec(), verdict));
    verdict
}

impl DisplayProfile {
    /// Reads a monitor's ICC profile. `None` when it cannot be read, does not describe RGB, or
    /// cannot be converted to (pixels then stay sRGB).
    pub fn from_icc(icc: &[u8]) -> Option<Self> {
        if is_exact_srgb_icc(icc) {
            return Some(Self { icc: icc.to_vec(), srgb: true });
        }
        let srgb = display_verdict(icc)?;
        Some(Self { icc: icc.to_vec(), srgb })
    }

    /// The profile as read, to tell one monitor's profile from another's.
    pub fn icc(&self) -> &[u8] {
        &self.icc
    }

    /// Whether the monitor shows sRGB as it is (within ±1 of every probe colour): then pixels
    /// need no conversion for it, and it is no different from having no profile.
    pub fn is_srgb(&self) -> bool {
        self.srgb
    }
}

impl fmt::Debug for DisplayProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DisplayProfile").field("icc_bytes", &self.icc.len()).field("srgb", &self.srgb).finish()
    }
}

impl PartialEq for DisplayProfile {
    fn eq(&self, other: &Self) -> bool {
        self.icc == other.icc
    }
}

/// Converts `decoded` (all frames) from its embedded ICC profile to the monitor's colour space
/// `target`, in place. Pixels with no usable RGB profile are taken as sRGB. One step from the
/// file's profile to the monitor's, so nothing is clipped to sRGB on the way; no pass at all when
/// the two are the same (a Display P3 photo on a Display P3 monitor). With no target, or an sRGB
/// one, exactly [`to_srgb`].
pub fn to_display(decoded: &mut Decoded, target: Option<&DisplayProfile>) -> Result<(), Skipped> {
    let Some(target) = target.filter(|t| !t.is_srgb()) else { return to_srgb(decoded) };
    let depth = depth_for(decoded.image.format())?;
    let src = decoded.info.icc_profile.clone();
    let outcome = resolve_lenient(src.as_deref(), Some(&target.icc), depth);
    if let Some(err) = outcome_error(&outcome) {
        return Err(err);
    }
    match &outcome {
        Outcome::Identity => Ok(()),
        _ => convert_all(decoded, &outcome),
    }
}

/// `img` (8 or 16-bit) in the profile `icc` (sRGB when `None` or unusable) converted to the
/// monitor's colour space `target`; returned as it is with no target, an sRGB one, float pixels,
/// or when nothing would change. For pixels that bypass [`to_display`]: quick previews and the
/// sRGB result of tone-mapping float pixels.
pub fn image_to_display(img: ImageBuf, icc: Option<&[u8]>, target: Option<&DisplayProfile>) -> ImageBuf {
    let Some(target) = target.filter(|t| !t.is_srgb()) else { return img };
    let Ok(depth) = depth_for(img.format()) else { return img };
    let outcome = resolve_lenient(icc, Some(&target.icc), depth);
    if matches!(outcome, Outcome::Identity) || outcome_error(&outcome).is_some() {
        return img;
    }
    apply_outcome(&img, &outcome).unwrap_or(img)
}

/// `img`, described by the ICC profile `icc`, converted to sRGB; `None` when it is sRGB already.
/// For saving to a format that cannot hold the profile.
pub fn image_to_srgb(img: &ImageBuf, icc: &[u8]) -> Result<Option<ImageBuf>, Skipped> {
    let depth = depth_for(img.format())?;
    if is_exact_srgb_icc(icc) {
        return Ok(None);
    }
    let outcome = resolve(Some(icc), None, depth);
    if let Some(err) = outcome_error(&outcome) {
        return Err(err);
    }
    match &outcome {
        Outcome::Identity => Ok(None),
        _ => apply_outcome(img, &outcome).map(Some).map_err(Skipped::Unreadable),
    }
}

/// Converts `decoded` (all frames) from its embedded ICC profile to sRGB in place.
pub fn to_srgb(decoded: &mut Decoded) -> Result<(), Skipped> {
    let Some(icc) = decoded.info.icc_profile.clone() else { return Err(Skipped::NoProfile) };
    let depth = depth_for(decoded.image.format())?;
    // already sRGB: the pixels are display-ready as decoded
    if is_exact_srgb_icc(&icc) {
        return Ok(());
    }
    let outcome = resolve(Some(&icc), None, depth);
    if let Some(err) = outcome_error(&outcome) {
        return Err(err);
    }
    match &outcome {
        Outcome::Identity => Ok(()),
        _ => convert_all(decoded, &outcome),
    }
}

/// Converts the still image and every animation frame of `decoded` from `src` to `dst`.
fn convert_all(decoded: &mut Decoded, outcome: &Outcome) -> Result<(), Skipped> {
    decoded.image = apply_outcome(&decoded.image, outcome).map_err(Skipped::Unreadable)?;
    if let Some(anim) = decoded.animation.as_mut() {
        for (i, frame) in anim.frames.iter_mut().enumerate() {
            // the first frame is the still image; keep them sharing pixels
            frame.image = if i == 0 {
                decoded.image.clone()
            } else {
                apply_outcome(&frame.image, outcome).map_err(Skipped::Unreadable)?
            };
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_detection() {
        let srgb = ColorProfile::new_srgb();
        assert!(is_identity(&srgb, &srgb));
        assert!(!is_identity(&ColorProfile::new_display_p3(), &srgb));
        assert!(!is_identity(&ColorProfile::new_adobe_rgb(), &srgb));
    }

    #[test]
    fn srgb_tagged_images_keep_their_pixel_buffer() {
        let img = ImageBuf::new(1, 1, PixelFormat::Rgba8, vec![10, 20, 30, 255]).unwrap();
        let info = iv_core::ImageInfo {
            format: iv_core::FormatId::Png,
            codec: "t",
            width: 1,
            height: 1,
            frame_count: Some(1),
            has_alpha: false,
            bits_per_channel: 8,
            orientation: iv_core::Orientation::Normal,
            icc_profile: Some(ColorProfile::new_srgb().encode().unwrap().into()),
            exif: None,
        };
        let mut d = Decoded::still(info, img.clone());
        assert_eq!(to_srgb(&mut d), Ok(()));
        assert_eq!(d.image.data().as_ptr(), img.data().as_ptr(), "no copy, no conversion");
    }

    fn test_img(w: u32, h: u32, format: PixelFormat) -> ImageBuf {
        let n = (w as usize) * (h as usize);
        match format {
            PixelFormat::Rgba8 => {
                let mut data = Vec::with_capacity(n * 4);
                let mut s = 0x9e37_79b9u32;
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

    /// Sequential moxcms reference, independent of the cache and of parallel chunking.
    fn reference_pixels(img: &ImageBuf, src_icc: Option<&[u8]>, dst_icc: Option<&[u8]>) -> Result<Option<Vec<u8>>, ()> {
        let src = match src_icc {
            Some(b) => ColorProfile::new_from_slice(b).map_err(|_| ())?,
            None => ColorProfile::new_srgb(),
        };
        let dst = match dst_icc {
            Some(b) => ColorProfile::new_from_slice(b).map_err(|_| ())?,
            None => ColorProfile::new_srgb(),
        };
        if is_identity(&src, &dst) {
            return Ok(None);
        }
        let opts = TransformOptions::default();
        let out = match img.format() {
            PixelFormat::Rgba8 => {
                let t = src.create_transform_8bit(Layout::Rgba, &dst, Layout::Rgba, opts).map_err(|_| ())?;
                let mut out = vec![0u8; img.data().len()];
                t.transform(img.data(), &mut out).map_err(|_| ())?;
                out
            }
            PixelFormat::Rgba16 => {
                let t = src.create_transform_16bit(Layout::Rgba, &dst, Layout::Rgba, opts).map_err(|_| ())?;
                let input: &[u16] = bytemuck::cast_slice(img.data());
                let mut out = vec![0u16; input.len()];
                t.transform(input, &mut out).map_err(|_| ())?;
                bytemuck::cast_slice(&out).to_vec()
            }
            PixelFormat::RgbaF32 => unreachable!(),
        };
        Ok(Some(out))
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        // FIPS 180-4 test vectors
        assert_eq!(
            sha256(b"").map(|b| format!("{b:02x}")).concat(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256(b"abc").map(|b| format!("{b:02x}")).concat(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn standard_srgb_profiles_are_recognised_exactly() {
        let encoded = ColorProfile::new_srgb().encode().unwrap();
        assert_eq!(encoded.len(), MOXCMS_SRGB_LEN);
        let mut normalized = encoded.clone();
        normalized[24..36].fill(0);
        assert_eq!(sha256(&normalized), MOXCMS_SRGB_SHA256);
        assert!(is_exact_srgb_icc(&encoded));
        assert!(!is_exact_srgb_icc(&ColorProfile::new_display_p3().encode().unwrap()));
        assert!(!is_exact_srgb_icc(&ColorProfile::new_adobe_rgb().encode().unwrap()));
        assert!(!is_exact_srgb_icc(&ColorProfile::new_pro_photo_rgb().encode().unwrap()));
        assert!(!is_exact_srgb_icc(b""));
        assert!(!is_exact_srgb_icc(b"not an ICC profile"));

        // ANY single-byte modification outside the colour-neutral creation-time field must fall
        // back to moxcms. (The timestamp itself is stamped per encode by moxcms and does not change
        // any colour value.)
        for i in 0..encoded.len() {
            let mut flipped = encoded.clone();
            flipped[i] ^= 0x01;
            if (24..36).contains(&i) {
                assert!(is_exact_srgb_icc(&flipped), "creation time only is colour-neutral");
            } else {
                assert!(!is_exact_srgb_icc(&flipped), "moxcms sRGB byte {i} flipped must not fast-path");
            }
        }
        let win = std::path::Path::new(r"C:\Windows\System32\spool\drivers\color\sRGB Color Space Profile.icm");
        if let Ok(bytes) = std::fs::read(win) {
            assert_eq!(bytes.len(), WINDOWS_SRGB_LEN);
            assert_eq!(sha256(&bytes), WINDOWS_SRGB_SHA256);
            assert!(is_exact_srgb_icc(&bytes));
            for i in 0..bytes.len() {
                let mut flipped = bytes.clone();
                flipped[i] ^= 0x80;
                assert!(!is_exact_srgb_icc(&flipped), "Windows sRGB byte {i} flipped must not fast-path");
            }
        }
    }

    #[test]
    fn flipped_srgb_falls_back_and_matches_moxcms() {
        let srgb = ColorProfile::new_srgb().encode().unwrap();
        let img = test_img(17, 13, PixelFormat::Rgba8);
        for at in [0usize, 128, srgb.len() / 2, srgb.len() - 1] {
            let mut flipped = srgb.clone();
            flipped[at] ^= 0x01;
            assert!(!is_exact_srgb_icc(&flipped));
            let got = image_to_srgb(&img, &flipped);
            match got {
                Ok(Some(out)) => {
                    assert_eq!(Ok(Some(out.data().to_vec())), reference_pixels(&img, Some(&flipped), None));
                }
                Ok(None) => assert_eq!(reference_pixels(&img, Some(&flipped), None), Ok(None)),
                Err(_) => assert!(reference_pixels(&img, Some(&flipped), None).is_err()),
            }
        }
    }

    #[test]
    fn parallel_conversion_is_bit_exact_with_sequential() {
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let adobe = ColorProfile::new_adobe_rgb().encode().unwrap();
        let srgb = ColorProfile::new_srgb().encode().unwrap();
        let sizes = [(1, 1), (33, 17), (1, 100_000), (256, 256), (513, 513), (257, 255)];
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        for (w, h) in sizes {
            for format in [PixelFormat::Rgba8, PixelFormat::Rgba16] {
                let img = test_img(w, h, format);
                for (src_icc, dst_icc) in [
                    (Some(p3.as_slice()), None),
                    (Some(adobe.as_slice()), None),
                    (None, Some(p3.as_slice())),
                    (Some(srgb.as_slice()), Some(p3.as_slice())),
                ] {
                    let expected = reference_pixels(&img, src_icc, dst_icc).unwrap();
                    // default pool (parallel on multi-core runners)
                    let outcome =
                        resolve(src_icc, dst_icc, if format == PixelFormat::Rgba8 { Depth::U8 } else { Depth::U16 });
                    let got = apply_outcome(&img, &outcome).unwrap();
                    let got_bytes = match (expected.as_ref(), &outcome) {
                        (Some(_), _) => got.data().to_vec(),
                        (None, Outcome::Identity) => img.data().to_vec(),
                        _ => panic!("expected identity outcome"),
                    };
                    if let Some(exp) = expected {
                        assert_eq!(got_bytes, exp, "{w}x{h} {format:?} default pool");
                    }
                    // forced 2-thread pool exercises the chunked path even if outer is 1 thread
                    let got2 = pool.install(|| {
                        let outcome = resolve(
                            src_icc,
                            dst_icc,
                            if format == PixelFormat::Rgba8 { Depth::U8 } else { Depth::U16 },
                        );
                        apply_outcome(&img, &outcome).unwrap()
                    });
                    assert_eq!(got2.data(), got.data(), "{w}x{h} {format:?} 2-thread pool");
                }
            }
        }
    }

    #[test]
    fn cache_is_bounded_and_evicts_distinct_profiles() {
        let base = ColorProfile::new_display_p3();
        let mut profiles = Vec::new();
        for seed in 0..40u32 {
            let mut p = base.clone();
            p.description = Some(moxcms::ProfileText::Localizable(vec![moxcms::LocalizableString::new(
                "en".to_string(),
                "US".to_string(),
                format!("evict seed {seed}"),
            )]));
            profiles.push(p.encode().unwrap());
        }
        let img = test_img(5, 3, PixelFormat::Rgba8);
        for (i, icc) in profiles.iter().enumerate() {
            let got = image_to_srgb(&img, icc).unwrap().expect("not sRGB");
            if i == 0 {
                assert_eq!(got.data().to_vec(), reference_pixels(&img, Some(icc), None).unwrap().unwrap());
            }
            let len = transform_cache().lock().unwrap().entries.len();
            assert!(len <= CACHE_CAPACITY, "cache grew to {len}");
        }
        let cache = transform_cache().lock().unwrap();
        assert!(
            !cache.entries.iter().any(|e| e.src.as_deref() == Some(profiles[0].as_slice())),
            "the oldest entry was evicted after cycling 40 profiles"
        );
    }

    #[test]
    fn concurrent_decodes_share_cache_and_stay_bit_exact() {
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let p3_monitor_icc = ColorProfile::new_display_p3().encode().unwrap();
        let img8 = test_img(128, 96, PixelFormat::Rgba8);
        let img16 = test_img(97, 65, PixelFormat::Rgba16);
        let ref8 = image_to_srgb(&img8, &p3).unwrap().unwrap().data().to_vec();
        let ref16 = image_to_srgb(&img16, &p3).unwrap().unwrap().data().to_vec();
        let mut handles = Vec::new();
        for t in 0..8 {
            let (p3, p3_monitor_icc, img8, img16, ref8, ref16) =
                (p3.clone(), p3_monitor_icc.clone(), img8.clone(), img16.clone(), ref8.clone(), ref16.clone());
            handles.push(std::thread::spawn(move || {
                for i in 0..6 {
                    if (t + i) % 2 == 0 {
                        assert_eq!(image_to_srgb(&img8, &p3).unwrap().unwrap().data(), ref8.as_slice());
                    } else {
                        assert_eq!(image_to_srgb(&img16, &p3).unwrap().unwrap().data(), ref16.as_slice());
                        let target = DisplayProfile::from_icc(&p3_monitor_icc).unwrap();
                        let shown = image_to_display(img8.clone(), Some(&p3), Some(&target));
                        assert_eq!(shown.data().as_ptr(), img8.data().as_ptr(), "same gamut untouched");
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(transform_cache().lock().unwrap().entries.len() <= CACHE_CAPACITY);
    }

    #[test]
    fn corrupt_and_non_rgb_profiles_are_reported_not_fast_pathed() {
        let img = test_img(8, 8, PixelFormat::Rgba8);
        assert!(matches!(image_to_srgb(&img, b"not an ICC profile"), Err(Skipped::Unreadable(_))));
        let mut truncated = ColorProfile::new_display_p3().encode().unwrap();
        truncated.truncate(truncated.len() / 3);
        assert!(matches!(image_to_srgb(&img, &truncated), Err(Skipped::Unreadable(_))));
        let grey = ColorProfile::new_gray_with_gamma(2.2).encode().unwrap();
        assert!(matches!(image_to_srgb(&img, &grey), Err(Skipped::NotRgb)));
        assert!(DisplayProfile::from_icc(&truncated).is_none());
        assert!(DisplayProfile::from_icc(&grey).is_none());
    }
}
