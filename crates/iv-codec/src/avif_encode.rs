//! Pixels to AVIF with the colour planes at half resolution (4:2:0, 4:2:2), which `ravif`
//! does not do: the AV1 frames are made with `rav1e` and put into the file with
//! `avif-serialize`, the two crates `ravif` itself is built on.
//!
//! Quality, speed and the encoder settings that follow from them are `ravif`'s, so that the
//! same numbers mean the same whichever way the colour is sampled. Those parts ([`quantizer`],
//! [`speed_settings`], [`min_tile_size`], the YCbCr conversion) are taken from `ravif` 0.13
//! (`src/av1encoder.rs`), which is under the BSD 3-Clause License:
//! Copyright (c) 2020, Kornel. All rights reserved.

use rav1e::prelude::*;

/// How the colour planes are sampled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Subsampling {
    /// Half the width.
    Cs422,
    /// Half the width and half the height.
    Cs420,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Settings<'a> {
    /// 1 to 100.
    pub quality: f32,
    /// 1 to 100, for the alpha plane.
    pub alpha_quality: f32,
    /// 1 (slow, small) to 10 (fast).
    pub speed: u8,
    /// 8 or 10 bits per sample in the file (the pixels given are 8-bit).
    pub depth: u8,
    pub subsampling: Subsampling,
    /// Raw EXIF (TIFF structure).
    pub exif: Option<&'a [u8]>,
}

/// `ravif`'s mapping of a quality (1–100) to an AV1 quantizer (0–255, lower is better).
fn quantizer(quality: f32) -> u8 {
    let q = quality / 100.;
    let x = if q >= 0.82 {
        (1. - q) * 2.6
    } else if q > 0.25 {
        q.mul_add(-0.5, 1. - 0.125)
    } else {
        1. - q
    };
    (x * 255.).round() as u8
}

/// `ravif`'s smallest tile side for a speed and quantizer: more, smaller tiles at higher speeds.
fn min_tile_size(speed: u8, quantizer: u8) -> usize {
    let size = match speed {
        0 => 4096,
        1 => 2048,
        2 => 1024,
        3 => 512,
        4 => 256,
        _ => 128,
    };
    if quantizer > self::quantizer(80.) { size * 2 } else { size }
}

/// `ravif`'s encoder settings for a speed and quantizer (its `SpeedTweaks::from_my_preset`).
fn speed_settings(speed: u8, quantizer: u8) -> SpeedSettings {
    let low_quality = quantizer < self::quantizer(55.);
    let high_quality = quantizer > self::quantizer(80.);
    // block sides in pixels
    let largest: u8 = if high_quality { 16 } else { 64 };
    let block = |side: u8| match side {
        4 => BlockSize::BLOCK_4X4,
        8 => BlockSize::BLOCK_8X8,
        16 => BlockSize::BLOCK_16X16,
        32 => BlockSize::BLOCK_32X32,
        _ => BlockSize::BLOCK_64X64,
    };

    let mut s = SpeedSettings::from_preset(speed);
    s.multiref = false;
    s.rdo_lookahead_frames = 1;
    s.scene_detection_mode = SceneDetectionSpeed::None;
    s.motion.include_near_mvs = false;
    s.motion.use_satd_subpel = false;
    s.fast_deblock = speed >= 7 && !high_quality;
    s.transform.reduced_tx_set = speed == 4 || speed >= 9;
    s.transform.tx_domain_rate = speed >= 10;
    s.transform.rdo_tx_decision = speed <= 4 && !high_quality;
    s.transform.enable_inter_tx_split = speed >= 9;
    s.partition.encode_bottomup = speed <= 2;
    s.cdef = low_quality && speed <= 9;
    s.lrf = low_quality && speed <= 8;
    s.sgr_complexity = if speed <= 2 { SGRComplexityLevel::Full } else { SGRComplexityLevel::Reduced };
    s.prediction.fine_directional_intra = speed <= 6;
    s.prediction.prediction_modes =
        if speed <= 1 { PredictionModesSetting::ComplexAll } else { PredictionModesSetting::Simple };
    let (min, max) = match speed {
        0 => (4, 64.min(largest)),
        1 if low_quality => (4, 64.min(largest)),
        2 if low_quality => (4, 32.min(largest)),
        1..=4 => (4, 16),
        5..=8 => (8, 16),
        _ => (16, 16),
    };
    s.partition.partition_range = PartitionRange::new(block(min), block(max));
    s
}

/// One plane: `width` samples a row, each of `bytes` bytes (little-endian when two).
struct PlaneData {
    data: Vec<u8>,
    width: usize,
    bytes: usize,
}

impl PlaneData {
    fn new(samples: &[u16], width: usize, depth: u8) -> Self {
        if depth > 8 {
            Self { data: samples.iter().flat_map(|s| s.to_le_bytes()).collect(), width, bytes: 2 }
        } else {
            Self { data: samples.iter().map(|s| *s as u8).collect(), width, bytes: 1 }
        }
    }
}

/// One still AV1 frame of `planes` (luma, then the two colour planes if any).
#[allow(clippy::too_many_arguments)]
fn av1<P: Pixel>(
    width: usize,
    height: usize,
    depth: u8,
    sampling: ChromaSampling,
    quantizer: u8,
    speed: u8,
    color: Option<ColorDescription>,
    planes: &[PlaneData],
) -> Result<Vec<u8>, String> {
    // as many tiles as there are threads to encode them, unless they would be tiny
    let tiles = rayon::current_num_threads().min(width * height / min_tile_size(speed, quantizer).pow(2));
    let config = Config::new().with_encoder_config(EncoderConfig {
        width,
        height,
        time_base: Rational::new(1, 1),
        sample_aspect_ratio: Rational::new(1, 1),
        bit_depth: depth.into(),
        chroma_sampling: sampling,
        chroma_sample_position: ChromaSamplePosition::Unknown,
        pixel_range: PixelRange::Full,
        color_description: color,
        mastering_display: None,
        content_light: None,
        enable_timing_info: false,
        still_picture: true,
        error_resilient: false,
        switch_frame_interval: 0,
        min_key_frame_interval: 0,
        max_key_frame_interval: 0,
        reservoir_frame_delay: None,
        low_latency: false,
        quantizer: quantizer.into(),
        min_quantizer: quantizer,
        bitrate: 0,
        tune: Tune::Psychovisual,
        tile_cols: 0,
        tile_rows: 0,
        tiles,
        film_grain_params: None,
        level_idx: None,
        speed_settings: speed_settings(speed, quantizer),
    });
    let mut ctx: Context<P> = config.new_context().map_err(|e| e.to_string())?;
    let mut frame = ctx.new_frame();
    for (plane, data) in frame.planes.iter_mut().zip(planes) {
        plane.copy_from_raw_u8(&data.data, data.width * data.bytes, data.bytes);
    }
    ctx.send_frame(frame).map_err(|e| e.to_string())?;
    ctx.flush();
    let mut out = Vec::new();
    loop {
        match ctx.receive_packet() {
            Ok(mut packet) => {
                if packet.frame_type == FrameType::KEY {
                    out.append(&mut packet.data);
                }
            }
            Err(EncoderStatus::Encoded | EncoderStatus::LimitReached) => return Ok(out),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// A plane at half the width (and, with `halve_rows`, half the height): each sample is the
/// mean of the two or four it stands for (the last one again where the size is odd).
fn halve(plane: &[f32], width: usize, height: usize, halve_rows: bool) -> (Vec<f32>, usize) {
    let w = width.div_ceil(2);
    let h = if halve_rows { height.div_ceil(2) } else { height };
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let rows = if halve_rows { [2 * y, (2 * y + 1).min(height - 1)] } else { [y, y] };
        for x in 0..w {
            let columns = [2 * x, (2 * x + 1).min(width - 1)];
            let sum: f32 = rows.iter().flat_map(|r| columns.iter().map(move |c| plane[r * width + c])).sum();
            out.push(sum / 4.0);
        }
    }
    (out, w)
}

/// Encodes 8-bit RGBA pixels (alpha not premultiplied). The alpha plane is left out when
/// every pixel is opaque.
pub(crate) fn encode(rgba: &[u8], width: usize, height: usize, s: &Settings<'_>) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || rgba.len() != width * height * 4 {
        return Err("the image is empty".into());
    }
    let depth = if s.depth > 8 { 10 } else { 8 };
    let max = f32::from((1u16 << depth) - 1);
    let scale = max / 255.0;
    let half = (max * 0.5).round();
    // BT.601, full range (what ravif writes)
    const KR: f32 = 0.2990;
    const KG: f32 = 0.5870;
    const KB: f32 = 0.1140;
    let count = width * height;
    let (mut luma, mut cb, mut cr) = (Vec::with_capacity(count), Vec::with_capacity(count), Vec::with_capacity(count));
    for p in rgba.as_chunks::<4>().0 {
        let (r, g, b) = (f32::from(p[0]) * scale, f32::from(p[1]) * scale, f32::from(p[2]) * scale);
        let y = KR * r + KG * g + KB * b;
        luma.push(y.round().clamp(0.0, max) as u16);
        cb.push((b - y) * (0.5 / (1.0 - KB)) + half);
        cr.push((r - y) * (0.5 / (1.0 - KR)) + half);
    }
    let rows = s.subsampling == Subsampling::Cs420;
    let (cb, chroma_width) = halve(&cb, width, height, rows);
    let (cr, _) = halve(&cr, width, height, rows);
    let whole = |plane: Vec<f32>| -> Vec<u16> { plane.into_iter().map(|v| v.round().clamp(0.0, max) as u16).collect() };
    let color_planes = [
        PlaneData::new(&luma, width, depth),
        PlaneData::new(&whole(cb), chroma_width, depth),
        PlaneData::new(&whole(cr), chroma_width, depth),
    ];
    let alpha_plane = rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 255).then(|| {
        // 8 bits spread over the depth, as ravif does
        let spread = |a: u8| if depth > 8 { (u16::from(a) << 2) | (u16::from(a) >> 6) } else { u16::from(a) };
        let alpha: Vec<u16> = rgba.as_chunks::<4>().0.iter().map(|p| spread(p[3])).collect();
        [PlaneData::new(&alpha, width, depth)]
    });

    let sampling = if rows { ChromaSampling::Cs420 } else { ChromaSampling::Cs422 };
    let description = ColorDescription {
        transfer_characteristics: TransferCharacteristics::SRGB,
        color_primaries: ColorPrimaries::BT709,
        matrix_coefficients: MatrixCoefficients::BT601,
    };
    let (q, alpha_q) = (quantizer(s.quality), quantizer(s.alpha_quality));
    let frame = |sampling, quantizer, color, planes: &[PlaneData]| {
        if depth > 8 {
            av1::<u16>(width, height, depth, sampling, quantizer, s.speed, color, planes)
        } else {
            av1::<u8>(width, height, depth, sampling, quantizer, s.speed, color, planes)
        }
    };
    let (color, alpha) = rayon::join(
        || frame(sampling, q, Some(description), &color_planes),
        || alpha_plane.as_ref().map(|planes| frame(ChromaSampling::Cs400, alpha_q, None, planes)),
    );
    let (color, alpha) = (color?, alpha.transpose()?);

    let mut file = avif_serialize::Aviffy::new();
    file.set_matrix_coefficients(avif_serialize::constants::MatrixCoefficients::Bt601)
        .set_chroma_subsampling((true, rows))
        // AV1's Main profile holds 4:2:0, 4:2:2 needs the Professional one
        .set_seq_profile(if rows { 0 } else { 2 });
    if let Some(exif) = s.exif.filter(|e| !e.is_empty()) {
        file.set_exif(exif.to_vec());
    }
    Ok(file.to_vec(&color, alpha.as_deref(), width as u32, height as u32, depth))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_planes_are_halved_by_averaging() {
        // 3x3: an odd size repeats the last column and row
        let plane: Vec<f32> = (0..9).map(|v| v as f32).collect();
        let (both, w) = halve(&plane, 3, 3, true);
        assert_eq!((w, both.len()), (2, 4));
        assert_eq!(both, [2.0, 3.5, 6.5, 8.0]);
        let (columns, w) = halve(&plane, 3, 3, false);
        assert_eq!((w, columns.len()), (2, 6));
        assert_eq!(columns, [0.5, 2.0, 3.5, 5.0, 6.5, 8.0]);
    }

    #[test]
    fn quality_maps_to_the_quantizer_as_in_ravif() {
        assert_eq!((quantizer(100.), quantizer(80.), quantizer(55.), quantizer(1.)), (0, 121, 153, 252));
        assert!((1..100).all(|q| quantizer(q as f32) >= quantizer(q as f32 + 1.)));
    }
}
