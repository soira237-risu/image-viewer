//! SVG / SVGZ rasterised with `resvg`.
//!
//! A vector image has no pixel size of its own, so it is rendered at its declared size but with
//! the long side at least [`MIN_LONG_SIDE`] (small icons stay sharp when fitted to the window)
//! and at most [`MAX_LONG_SIDE`].

use std::sync::{Arc, OnceLock};

use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, Orientation, PixelFormat, Result, Source};
use resvg::{tiny_skia, usvg};

use crate::decoder::{Decoded, Decoder, DecoderInfo};

const ID: &str = "resvg";
pub const MIN_LONG_SIDE: f32 = 1024.0;
pub const MAX_LONG_SIDE: f32 = 8192.0;

/// A preview is only rendered when the full raster is at least this many times larger than the
/// requested side (so at least 4x the pixels): below that, rasterising a second time saves too
/// little to be worth it.
const PREVIEW_MIN_SHRINK: f32 = 2.0;

pub struct SvgDecoder {
    info: DecoderInfo,
}

impl Default for SvgDecoder {
    fn default() -> Self {
        Self { info: DecoderInfo { id: ID, name: "resvg", formats: &[FormatId::Svg], priority: 100 } }
    }
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::decode(ID, e)
}

/// System fonts, loaded once and only for documents that contain text (loading costs ~100 ms).
fn system_fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

fn parse(bytes: &[u8]) -> Result<usvg::Tree> {
    let mut opt = usvg::Options {
        // Only images embedded as `data:` URLs are drawn. By default usvg reads any other href
        // as a file path: an SVG from the internet could pull local files into the picture, or
        // make Windows connect to an SMB share (`\\host\x.png`) and send the user's credentials,
        // and prefetching would do that without the file even being opened.
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    // SVGZ is gzip; look for text in the decompressed form only when cheap to tell
    let has_text = bytes.windows(5).any(|w| w == b"<text") || bytes.starts_with(&[0x1F, 0x8B]);
    if has_text {
        opt.fontdb = system_fonts();
    }
    usvg::Tree::from_data(bytes, &opt).map_err(err)
}

/// Raster size for a document of `size` (declared CSS pixels).
pub fn raster_size(width: f32, height: f32) -> (u32, u32) {
    let long = width.max(height).max(1.0);
    let scale = long.clamp(MIN_LONG_SIDE, MAX_LONG_SIDE) / long;
    (((width * scale).round() as u32).max(1), ((height * scale).round() as u32).max(1))
}

fn info_from(tree: &usvg::Tree, format: FormatId) -> ImageInfo {
    let size = tree.size();
    let (width, height) = raster_size(size.width(), size.height());
    ImageInfo {
        format,
        codec: ID,
        width,
        height,
        frame_count: Some(1),
        has_alpha: true,
        bits_per_channel: 8,
        orientation: Orientation::Normal,
        icc_profile: None,
        exif: None,
    }
}

/// The preview raster size: the full raster scaled to have the requested longest side, keeping
/// the full raster's shape (the same rounding of its two sides).
fn preview_size(width: u32, height: u32, target_side: u32) -> (u32, u32) {
    let long = width.max(height);
    let target = target_side.max(1).min(long);
    let scale = target as f64 / long as f64;
    (((width as f64 * scale).round() as u32).max(1), ((height as f64 * scale).round() as u32).max(1))
}

/// Rasterises `tree` at `width`×`height` and returns straight-alpha RGBA.
fn render(tree: &usvg::Tree, width: u32, height: u32, cancel: &CancelToken) -> Result<ImageBuf> {
    ImageBuf::byte_len(width, height, PixelFormat::Rgba8)?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or_else(|| err("cannot allocate canvas"))?;
    let size = tree.size();
    let transform = tiny_skia::Transform::from_scale(width as f32 / size.width(), height as f32 / size.height());
    cancel.check()?;
    resvg::render(tree, transform, &mut pixmap.as_mut());
    cancel.check()?;
    // tiny-skia stores premultiplied alpha; the pipeline uses straight alpha
    let rgba: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    ImageBuf::new(width, height, PixelFormat::Rgba8, rgba)
}

impl Decoder for SvgDecoder {
    fn info(&self) -> &DecoderInfo {
        &self.info
    }

    fn probe(&self, src: &Source, format: FormatId) -> Result<ImageInfo> {
        Ok(info_from(&parse(&src.read_all()?)?, format))
    }

    fn preview(
        &self,
        src: &Source,
        format: FormatId,
        target_side: u32,
        cancel: &CancelToken,
    ) -> Result<Option<ImageBuf>> {
        cancel.check()?;
        let tree = parse(&src.read_all()?)?;
        let info = info_from(&tree, format);
        let full_long = info.width.max(info.height);
        let target = target_side.max(1);
        if (full_long as f32) < (target as f32) * PREVIEW_MIN_SHRINK {
            return Ok(None);
        }
        let (width, height) = preview_size(info.width, info.height, target);
        let image = render(&tree, width, height, cancel)?;
        Ok(Some(image))
    }

    fn decode(&self, src: &Source, format: FormatId, cancel: &CancelToken) -> Result<Decoded> {
        cancel.check()?;
        let tree = parse(&src.read_all()?)?;
        let info = info_from(&tree, format);
        let image = render(&tree, info.width, info.height, cancel)?;
        Ok(Decoded::still(info, image))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_documents_are_enlarged_and_huge_ones_capped() {
        assert_eq!(raster_size(24.0, 12.0), (1024, 512));
        assert_eq!(raster_size(2000.0, 1000.0), (2000, 1000));
        assert_eq!(raster_size(20000.0, 10000.0), (8192, 4096));
    }

    #[test]
    fn renders_shapes_with_straight_alpha() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50">
            <rect x="0" y="0" width="50" height="50" fill="#ff0000"/>
            <rect x="50" y="0" width="50" height="50" fill="#0000ff" fill-opacity="0.5"/>
        </svg>"##;
        let d = SvgDecoder::default()
            .decode(&Source::from_bytes("a.svg", svg.to_vec()), FormatId::Svg, &CancelToken::never())
            .unwrap();
        assert_eq!((d.image.width(), d.image.height()), (1024, 512));
        let px = |x: u32, y: u32| {
            let i = ((y * 1024 + x) * 4) as usize;
            d.image.data()[i..i + 4].to_vec()
        };
        assert_eq!(px(100, 256), vec![255, 0, 0, 255]);
        let half = px(900, 256);
        assert_eq!(&half[..3], &[0, 0, 255], "straight colour, not darkened by premultiplication");
        assert!((half[3] as i32 - 128).abs() <= 1, "{half:?}");
    }

    fn green_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn base64(bytes: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in bytes.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
            }
        }
        s
    }

    /// The decoded (or previewed) image of an SVG whose only content is `<image href="{href}">`.
    fn image_alpha(href: &str, preview: bool) -> u8 {
        let side = if preview { 2048 } else { 1024 };
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{side}" height="{side}">
                <image x="0" y="0" width="{side}" height="{side}" xlink:href="{href}"/>
            </svg>"#
        );
        let src = Source::from_bytes("a.svg", svg.into_bytes());
        let dec = SvgDecoder::default();
        let image = if preview {
            dec.preview(&src, FormatId::Svg, 512, &CancelToken::never()).unwrap().expect("a preview")
        } else {
            dec.decode(&src, FormatId::Svg, &CancelToken::never()).unwrap().image
        };
        let (x, y) = (image.width() / 2, image.height() / 2);
        image.data()[((y * image.width() + x) * 4 + 3) as usize]
    }

    fn centre_alpha(href: &str) -> u8 {
        image_alpha(href, false)
    }

    fn centre_alpha_preview(href: &str) -> u8 {
        image_alpha(href, true)
    }

    fn sample(image: &ImageBuf, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * image.width() + x) * 4) as usize;
        image.data()[i..i + 4].try_into().unwrap()
    }

    fn svg_of(body: &str, width: &str, height: &str) -> Source {
        let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}">{body}</svg>"#);
        Source::from_bytes("a.svg", svg.into_bytes())
    }

    #[test]
    fn preview_shape_matches_the_full_raster() {
        let body = r##"<rect width="100%" height="100%" fill="#123456"/>"##;
        let view_box_only = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 600 300">
            <rect width="100%" height="100%" fill="#123456"/></svg>"##
            .to_vec();
        let cases = [
            ("wide", svg_of(body, "800", "400"), 1024u32, 512u32),
            ("tall", svg_of(body, "400", "800"), 512, 1024),
            ("square", svg_of(body, "800", "800"), 1024, 1024),
            ("viewBox", Source::from_bytes("a.svg", view_box_only), 1024, 512),
        ];
        for (name, src, want_w, want_h) in cases {
            let dec = SvgDecoder::default();
            let full = dec.decode(&src, FormatId::Svg, &CancelToken::never()).unwrap();
            let (fw, fh) = (full.image.width(), full.image.height());
            assert_eq!((fw, fh), (want_w, want_h), "{name}");
            let preview = dec.preview(&src, FormatId::Svg, 256, &CancelToken::never()).unwrap().expect("preview");
            let (pw, ph) = (preview.width(), preview.height());
            assert_eq!(pw.max(ph), 256, "{name}: preview longest side");
            let full_ratio = fw as f64 / fh as f64;
            let preview_ratio = pw as f64 / ph as f64;
            assert!((preview_ratio / full_ratio - 1.0).abs() < 0.02, "{name}: full {fw}x{fh}, preview {pw}x{ph}");
        }
    }

    #[test]
    fn preview_matches_the_shrunk_full_render() {
        let src = svg_of(
            r##"<rect x="0" y="0" width="400" height="800" fill="#ff0000"/>
                <rect x="400" y="0" width="400" height="400" fill="#0000ff" fill-opacity="0.5"/>
                <rect x="400" y="400" width="400" height="400" fill="#00ff00" fill-opacity="0"/>"##,
            "800",
            "800",
        );
        let dec = SvgDecoder::default();
        let full = dec.decode(&src, FormatId::Svg, &CancelToken::never()).unwrap();
        let preview = dec.preview(&src, FormatId::Svg, 256, &CancelToken::never()).unwrap().expect("preview");
        assert_eq!((preview.width(), preview.height()), (256, 256));
        assert_eq!((full.image.width(), full.image.height()), (1024, 1024));

        let full_rgba = image::RgbaImage::from_raw(1024, 1024, full.image.data().to_vec()).unwrap();
        let shrunk = image::imageops::resize(&full_rgba, 256, 256, image::imageops::FilterType::Triangle);
        for (x, y) in [(32, 128), (64, 64), (220, 64), (220, 220), (64, 192)] {
            let a = sample(&preview, x, y);
            let b = shrunk.get_pixel(x, y).0;
            for c in 0..4 {
                assert!((a[c] as i32 - b[c] as i32).abs() <= 6, "({x},{y}) preview {a:?} vs shrunk full {b:?}");
            }
        }
        let blue = sample(&preview, 220, 64);
        assert_eq!(&blue[..3], &[0, 0, 255]);
        assert!((blue[3] as i32 - 128).abs() <= 2, "{blue:?}");
        assert_eq!(sample(&preview, 220, 220)[3], 0);
    }

    #[test]
    fn small_and_near_target_svgs_have_no_preview() {
        let src = svg_of(r##"<rect width="100%" height="100%" fill="#ff0000"/>"##, "48", "48");
        let dec = SvgDecoder::default();
        let full = dec.decode(&src, FormatId::Svg, &CancelToken::never()).unwrap();
        assert_eq!((full.image.width(), full.image.height()), (1024, 1024));
        for target in [1024, 1920, 2048, 600] {
            assert!(
                dec.preview(&src, FormatId::Svg, target, &CancelToken::never()).unwrap().is_none(),
                "target {target}"
            );
        }
        // at half the full side the preview is still offered, and a zero target gives one pixel
        assert_eq!(dec.preview(&src, FormatId::Svg, 512, &CancelToken::never()).unwrap().unwrap().width(), 512);
        let one = dec.preview(&src, FormatId::Svg, 0, &CancelToken::never()).unwrap().unwrap();
        assert_eq!((one.width(), one.height()), (1, 1));
        assert_eq!(preview_size(8192, 1, 256), (256, 1), "a sliver keeps at least one pixel");
    }

    #[test]
    fn preview_errors_and_cancellation_match_decode() {
        let valid = br##"<svg xmlns="http://www.w3.org/2000/svg" width="800" height="800">
            <rect width="100%" height="100%" fill="#ff0000"/></svg>"##;
        let bad_cases: [Vec<u8>; 3] = [
            b"<svg xmlns='http://www.w3.org/2000/svg'><rect></svg>".to_vec(),
            valid[..valid.len() / 2].to_vec(),
            Vec::new(),
        ];
        let dec = SvgDecoder::default();
        for bad in bad_cases {
            let src = Source::from_bytes("bad.svg", bad);
            let decode_err = dec.decode(&src, FormatId::Svg, &CancelToken::never()).unwrap_err().to_string();
            let preview_err = dec.preview(&src, FormatId::Svg, 256, &CancelToken::never()).unwrap_err().to_string();
            assert_eq!(decode_err, preview_err);
            assert!(matches!(dec.preview(&src, FormatId::Svg, 256, &CancelToken::never()), Err(Error::Decode { .. })));
        }

        let cancel = CancelToken::new();
        cancel.cancel();
        let big = svg_of(r##"<rect width="100%" height="100%" fill="#ff0000"/>"##, "2000", "2000");
        assert!(matches!(dec.preview(&big, FormatId::Svg, 256, &cancel), Err(Error::Cancelled)));
    }

    #[test]
    fn external_image_files_are_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("secret.png");
        std::fs::write(&png, green_png()).unwrap();
        // absolute path, file URL and a relative name resolved from the working directory
        assert_eq!(centre_alpha(&png.display().to_string()), 0, "absolute path");
        assert_eq!(centre_alpha(&format!("file:///{}", png.display().to_string().replace('\\', "/"))), 0);
        // relative to the working directory (the temp folder can be on another drive, as on CI,
        // so this file goes in a short-lived folder under the working directory)
        let cwd = std::env::current_dir().unwrap();
        let local = tempfile::tempdir_in(&cwd).unwrap();
        std::fs::write(local.path().join("secret.png"), green_png()).unwrap();
        let rel = local.path().join("secret.png").strip_prefix(&cwd).unwrap().to_path_buf();
        assert!(rel.is_relative() && rel.is_file());
        assert_eq!(centre_alpha(&rel.display().to_string()), 0, "relative path");
        // an embedded image is part of the document and still drawn
        let embedded = format!("data:image/png;base64,{}", base64(&green_png()));
        assert_eq!(centre_alpha(&embedded), 255);
        // the preview resolver refuses external files the same way
        assert_eq!(centre_alpha_preview(&png.display().to_string()), 0, "preview: absolute path");
        assert_eq!(
            centre_alpha_preview(&format!("file:///{}", png.display().to_string().replace('\\', "/"))),
            0,
            "preview: file URL"
        );
        assert_eq!(centre_alpha_preview(&rel.display().to_string()), 0, "preview: relative path");
        assert_eq!(centre_alpha_preview(&embedded), 255, "preview: embedded image is drawn");
    }
}
