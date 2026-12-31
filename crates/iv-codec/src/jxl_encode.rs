//! Pixels and JPEG files to JPEG XL through libjxl's own encoder API (`jxl/encode.h`).
//!
//! The declarations come from `gamut-jxl-sys`; the library is the one `iv-libjxl` builds and
//! links. Encoding runs on the current rayon pool through a `JxlParallelRunner` callback.

use std::ffi::c_void;

use gamut_jxl_sys::encode::{self as sys, JxlEncoderFrameSettingId as Setting};
use gamut_jxl_sys::types as ty;

use crate::jxl_runner::{JxlParallelRunner, rayon_parallel_runner};

// `JxlEncoderFrameSettingId` values `gamut-jxl-sys` has no names for (`jxl/encode.h`).
const DECODING_SPEED: Setting = Setting(1);
const PHOTON_NOISE: Setting = Setting(5);
const PATCHES: Setting = Setting(8);
const GROUP_ORDER: Setting = Setting(13);
const RESPONSIVE: Setting = Setting(16);
const PROGRESSIVE_AC: Setting = Setting(17);
const PROGRESSIVE_DC: Setting = Setting(19);
const JPEG_RECON_LFS: Setting = Setting(42);

/// Pixels from which waking the rayon pool is cheaper than the encoding it saves (matching the
/// threshold pixel preparation uses). Tiny images stay on libjxl's single-thread runner.
const PARALLEL_PIXELS: usize = 64 * 1024;
/// Compressed JPEG size from which lossless recompression uses the parallel runner.
const PARALLEL_JPEG_BYTES: usize = 64 * 1024;

unsafe extern "C" {
    /// `JxlEncoderFrameSettingsSetFloatOption` (`jxl/encode.h`), not declared by `gamut-jxl-sys`.
    fn JxlEncoderFrameSettingsSetFloatOption(
        frame_settings: *mut sys::JxlEncoderFrameSettings,
        option: Setting,
        value: f32,
    ) -> sys::JxlEncoderStatus;

    /// `JxlEncoderSetParallelRunner` (`jxl/encode.h`), not declared by `gamut-jxl-sys`.
    fn JxlEncoderSetParallelRunner(
        enc: *mut sys::JxlEncoder,
        parallel_runner: JxlParallelRunner,
        parallel_runner_opaque: *mut c_void,
    ) -> sys::JxlEncoderStatus;
}

/// Makes this encoder run libjxl's tasks on the current rayon pool.
fn set_parallel_runner(enc: &Encoder) -> Result<(), String> {
    // SAFETY: `enc.0` is a freshly created encoder and no output exists yet; the callback matches
    // `JxlParallelRunner` and needs no runner opaque state.
    enc.check(
        unsafe { JxlEncoderSetParallelRunner(enc.0, rayon_parallel_runner, std::ptr::null_mut()) },
        "parallel runner",
    )
}

/// Losslessly recompresses a JPEG codestream into JPEG XL (the `jbrd` reconstruction path),
/// setting the same rayon parallel runner as [`encode`].
///
/// The frame is written without adaptive LF smoothing, which libjxl turns on by default for 4:4:4
/// JPEGs since 0.13: decoders before that (libjxl 0.12, jxl-oxide 0.12) cannot give the JPEG back
/// from a smoothed frame.
pub(crate) fn recompress_jpeg(jpeg: &[u8], effort: i64) -> Result<Vec<u8>, String> {
    if jpeg.is_empty() {
        return Err("the JPEG is empty".into());
    }
    // SAFETY: `jpeg` is a valid slice for the whole call and every libjxl pointer below stays
    // valid until the call that uses it returns; the encoder handle is freed by `Encoder`'s drop.
    unsafe {
        let handle = sys::JxlEncoderCreate(std::ptr::null());
        if handle.is_null() {
            return Err("out of memory".into());
        }
        let enc = Encoder(handle);
        if jpeg.len() >= PARALLEL_JPEG_BYTES {
            set_parallel_runner(&enc)?;
        }
        enc.check(sys::JxlEncoderUseContainer(enc.0, ty::JxlBool::TRUE), "container")?;
        enc.check(sys::JxlEncoderStoreJPEGMetadata(enc.0, ty::JxlBool::TRUE), "JPEG metadata")?;
        let frame = sys::JxlEncoderFrameSettingsCreate(enc.0, std::ptr::null());
        if frame.is_null() {
            return Err("out of memory".into());
        }
        enc.check(sys::JxlEncoderFrameSettingsSetOption(frame, Setting::EFFORT, effort), "effort")?;
        enc.check(sys::JxlEncoderFrameSettingsSetOption(frame, JPEG_RECON_LFS, 0), "LF smoothing")?;
        enc.check(sys::JxlEncoderAddJPEGFrame(frame, jpeg.as_ptr(), jpeg.len()), "JPEG")?;
        sys::JxlEncoderCloseInput(enc.0);

        finish(&enc)
    }
}

/// Which of JPEG XL's two coding tools a lossy frame uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    /// libjxl chooses.
    Auto,
    VarDct,
    Modular,
}

/// How a frame is encoded.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Settings<'a> {
    /// The Butteraugli distance of a lossy encode (0 < d <= 25); `None` is lossless.
    pub distance: Option<f32>,
    /// 1 (fast) to 9 (small).
    pub effort: i64,
    /// For a lossy encode; a lossless one is always modular.
    pub tool: Tool,
    /// A coarse picture first and detail as more of the file arrives (what `cjxl -p` sets).
    pub progressive: bool,
    /// 0 (smallest) to 4 (fastest to decode).
    pub decoding_speed: i64,
    /// Film grain added on decoding, as the ISO it resembles; 0 is none.
    pub photon_noise_iso: f32,
    /// The profile describing the samples; `None` is sRGB (gray sRGB for gray samples).
    pub icc: Option<&'a [u8]>,
    /// Raw EXIF (TIFF structure): written into a box, which makes the file a container.
    pub exif: Option<&'a [u8]>,
}

/// Interleaved samples, `channels` per pixel.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Samples<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

/// Destroys the encoder when it goes out of scope.
struct Encoder(*mut sys::JxlEncoder);

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the handle came from JxlEncoderCreate and is destroyed once
        unsafe { sys::JxlEncoderDestroy(self.0) };
    }
}

impl Encoder {
    fn check(&self, status: sys::JxlEncoderStatus, doing: &str) -> Result<(), String> {
        if status == sys::JxlEncoderStatus::SUCCESS {
            return Ok(());
        }
        // SAFETY: the handle is live
        let code = unsafe { sys::JxlEncoderGetError(self.0) };
        let why = match code {
            sys::JxlEncoderError::OOM => "out of memory".to_string(),
            sys::JxlEncoderError::BAD_INPUT => "invalid input".to_string(),
            sys::JxlEncoderError::NOT_SUPPORTED => "not supported".to_string(),
            sys::JxlEncoderError::API_USAGE => "wrong use of the encoder".to_string(),
            other => format!("libjxl error {}", other.0),
        };
        Err(format!("{doing}: {why}"))
    }
}

/// Drains the encoder's output after `JxlEncoderCloseInput` into one buffer.
fn finish(enc: &Encoder) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = 64 * 1024;
    loop {
        let filled = out.len();
        out.resize(filled + chunk, 0u8);
        // SAFETY: `out` was just resized to `filled + chunk`, so `filled` is in bounds.
        let mut next = unsafe { out.as_mut_ptr().add(filled) };
        let mut room = chunk;
        // SAFETY: `enc.0` is live, `next` points into the writable tail of `out` with `room`
        // bytes available, and `room` is at least 64 KiB (libjxl requires at least 32).
        let status = unsafe { sys::JxlEncoderProcessOutput(enc.0, &mut next, &mut room) };
        out.truncate(filled + chunk - room);
        match status {
            sys::JxlEncoderStatus::SUCCESS => return Ok(out),
            sys::JxlEncoderStatus::NEED_MORE_OUTPUT => chunk = (chunk * 2).min(64 * 1024 * 1024),
            other => {
                enc.check(other, "encoding")?;
                return Err("encoding failed".into());
            }
        }
    }
}

fn truth(on: bool) -> ty::JxlBool {
    if on { ty::JxlBool::TRUE } else { ty::JxlBool::FALSE }
}

/// Encodes one still image of `width` x `height` pixels with `channels` samples each: 1 gray,
/// 2 gray and alpha, 3 RGB, 4 RGBA.
pub(crate) fn encode(
    width: u32,
    height: u32,
    channels: u32,
    samples: Samples<'_>,
    s: &Settings<'_>,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || !(1..=4).contains(&channels) {
        return Err("the image is empty".into());
    }
    let count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(channels as usize))
        .ok_or("the image is too large")?;
    let (buffer, len, bits, data_type) = match samples {
        Samples::U8(px) => (px.as_ptr().cast::<c_void>(), px.len(), 8, ty::JxlDataType::UINT8),
        Samples::U16(px) => (px.as_ptr().cast::<c_void>(), px.len(), 16, ty::JxlDataType::UINT16),
    };
    if len != count {
        return Err(format!("{len} samples for a {width}x{height} image of {channels} channels"));
    }
    let has_alpha = channels.is_multiple_of(2);
    let color_channels = channels - u32::from(has_alpha);
    let exif = s.exif.filter(|e| !e.is_empty());

    // SAFETY: every pointer handed to libjxl below outlives the call it is handed to, the
    // sample buffer holds `count` samples of the declared type (checked above), and the
    // structures are the ones `jxl/encode.h` declares (from gamut-jxl-sys).
    unsafe {
        let handle = sys::JxlEncoderCreate(std::ptr::null());
        if handle.is_null() {
            return Err("out of memory".into());
        }
        let enc = Encoder(handle);
        if (width as usize).saturating_mul(height as usize) >= PARALLEL_PIXELS {
            set_parallel_runner(&enc)?;
        }
        // boxes need the container; without them the bare codestream is smaller
        enc.check(sys::JxlEncoderUseContainer(enc.0, truth(exif.is_some())), "container")?;
        if exif.is_some() {
            enc.check(sys::JxlEncoderUseBoxes(enc.0), "boxes")?;
        }

        let mut info = std::mem::MaybeUninit::<ty::JxlBasicInfo>::zeroed();
        sys::JxlEncoderInitBasicInfo(info.as_mut_ptr());
        let mut info = info.assume_init();
        info.xsize = width;
        info.ysize = height;
        info.bits_per_sample = bits;
        info.exponent_bits_per_sample = 0;
        info.num_color_channels = color_channels;
        info.num_extra_channels = u32::from(has_alpha);
        info.alpha_bits = if has_alpha { bits } else { 0 };
        info.alpha_exponent_bits = 0;
        // a lossless frame keeps the samples in their own colour space
        info.uses_original_profile = truth(s.distance.is_none());
        enc.check(sys::JxlEncoderSetBasicInfo(enc.0, &info), "image size")?;

        match s.icc {
            Some(icc) => enc.check(sys::JxlEncoderSetICCProfile(enc.0, icc.as_ptr(), icc.len()), "ICC profile")?,
            None => {
                let mut color = std::mem::MaybeUninit::<ty::JxlColorEncoding>::zeroed();
                sys::JxlColorEncodingSetToSRGB(color.as_mut_ptr(), truth(color_channels == 1));
                enc.check(sys::JxlEncoderSetColorEncoding(enc.0, color.as_ptr()), "colour space")?;
            }
        }

        let frame = sys::JxlEncoderFrameSettingsCreate(enc.0, std::ptr::null());
        if frame.is_null() {
            return Err("out of memory".into());
        }
        match s.distance {
            None => enc.check(sys::JxlEncoderSetFrameLossless(frame, ty::JxlBool::TRUE), "lossless")?,
            Some(distance) => enc.check(sys::JxlEncoderSetFrameDistance(frame, distance), "distance")?,
        }
        let set = |option: Setting, value: i64, doing: &str| {
            enc.check(sys::JxlEncoderFrameSettingsSetOption(frame, option, value), doing)
        };
        set(Setting::EFFORT, s.effort, "effort")?;
        // libjxl refuses the DCT for a lossless frame: there the choice does not apply
        if s.distance.is_some() {
            match s.tool {
                Tool::Auto => {}
                Tool::VarDct => set(Setting::MODULAR, 0, "coding tool")?,
                Tool::Modular => set(Setting::MODULAR, 1, "coding tool")?,
            }
        }
        if s.progressive {
            // what `cjxl --progressive` turns on: a progressive DC frame and progressive AC
            // for the DCT, the squeeze transform for modular, the centre of the picture
            // first, and no patches (they are not progressive)
            set(PROGRESSIVE_DC, 1, "progressive")?;
            set(PROGRESSIVE_AC, 1, "progressive")?;
            set(RESPONSIVE, 1, "progressive")?;
            set(GROUP_ORDER, 1, "progressive")?;
            set(PATCHES, 0, "progressive")?;
        }
        if s.decoding_speed > 0 {
            set(DECODING_SPEED, s.decoding_speed, "decoding speed")?;
        }
        // the noise is added when the file is decoded: a lossless file would no longer decode to
        // its original, so there it does not apply (like the coding tool)
        if s.photon_noise_iso > 0.0 && s.distance.is_some() {
            let status = JxlEncoderFrameSettingsSetFloatOption(frame, PHOTON_NOISE, s.photon_noise_iso);
            enc.check(status, "film noise")?;
        }

        let format =
            ty::JxlPixelFormat { num_channels: channels, data_type, endianness: ty::JxlEndianness::NATIVE, align: 0 };
        let bytes = count * (bits as usize / 8);
        enc.check(sys::JxlEncoderAddImageFrame(frame, &format, buffer, bytes), "pixels")?;

        if let Some(exif) = exif {
            // the box starts with the offset of the TIFF header within it
            let mut payload = vec![0u8; 4];
            payload.extend_from_slice(exif);
            let status = sys::JxlEncoderAddBox(
                enc.0,
                b"Exif".as_ptr().cast(),
                payload.as_ptr(),
                payload.len(),
                ty::JxlBool::FALSE,
            );
            enc.check(status, "EXIF")?;
        }
        sys::JxlEncoderCloseInput(enc.0);

        finish(&enc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_rejects_empty_dimensions() {
        let settings = Settings {
            distance: Some(1.0),
            effort: 7,
            tool: Tool::Auto,
            progressive: false,
            decoding_speed: 0,
            photon_noise_iso: 0.0,
            icc: None,
            exif: None,
        };
        assert!(encode(0, 1, 4, Samples::U8(&[]), &settings).is_err());
        assert!(encode(1, 0, 4, Samples::U8(&[]), &settings).is_err());
        assert!(encode(0, 0, 4, Samples::U16(&[]), &settings).is_err());
    }
}
