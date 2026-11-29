//! Pixels to JPEG XL through libjxl's own encoder API (`jxl/encode.h`), for the frame settings
//! `gamut-jxl` does not pass on: progressive decoding, the decoding speed tier, film noise.
//!
//! The declarations come from `gamut-jxl-sys`; the library is the one `iv-libjxl` builds and
//! links. As there, no parallel runner is set: one image is encoded on the calling thread.

use std::ffi::c_void;

use gamut_jxl_sys::encode::{self as sys, JxlEncoderFrameSettingId as Setting};
use gamut_jxl_sys::types as ty;

// `JxlEncoderFrameSettingId` values `gamut-jxl-sys` has no names for (`jxl/encode.h`).
const DECODING_SPEED: Setting = Setting(1);
const PHOTON_NOISE: Setting = Setting(5);
const PATCHES: Setting = Setting(8);
const GROUP_ORDER: Setting = Setting(13);
const RESPONSIVE: Setting = Setting(16);
const PROGRESSIVE_AC: Setting = Setting(17);
const PROGRESSIVE_DC: Setting = Setting(19);

unsafe extern "C" {
    /// `JxlEncoderFrameSettingsSetFloatOption` (`jxl/encode.h`), not declared by `gamut-jxl-sys`.
    fn JxlEncoderFrameSettingsSetFloatOption(
        frame_settings: *mut sys::JxlEncoderFrameSettings,
        option: Setting,
        value: f32,
    ) -> sys::JxlEncoderStatus;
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

        let mut out = Vec::new();
        let mut chunk = 64 * 1024;
        loop {
            let filled = out.len();
            out.resize(filled + chunk, 0u8);
            let mut next = out.as_mut_ptr().add(filled);
            let mut room = chunk;
            let status = sys::JxlEncoderProcessOutput(enc.0, &mut next, &mut room);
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
}
