//! Thumbnails as Windows Explorer shows them: small, upright, 8-bit, made from a file the shell
//! hands over as a stream. The COM side lives in `crates/iv-thumb`; this part has no window and
//! no COM, so it is tested here.

use std::io::{Read, Seek};

use iv_codec::Registry;
use iv_codec::color::image_to_srgb;
use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, PixelFormat, Result, Source};

/// The class id of the viewer's thumbnail provider (`crates/iv-thumb`), which registering in
/// the settings window writes: `{d8db828f-95c2-42e9-aeb2-8024b33517f1}`.
pub const PROVIDER_CLSID: u128 = 0xd8db828f_95c2_42e9_aeb2_8024b33517f1;

/// The provider's class id as the registry writes it, with braces.
pub fn provider_clsid_text() -> String {
    let v = PROVIDER_CLSID;
    format!(
        "{{{:08x}-{:04x}-{:04x}-{:04x}-{:012x}}}",
        v >> 96,
        (v >> 80) & 0xffff,
        (v >> 64) & 0xffff,
        (v >> 48) & 0xffff,
        v & 0xffff_ffff_ffff
    )
}

/// Largest file read for a thumbnail when it is not an archive (an archive is read in place).
pub const MAX_IMAGE_BYTES: u64 = crate::archive::MAX_ENTRY_BYTES;

/// The size of an image of `width`×`height` made to fit in a square of `side`, keeping its
/// shape; never enlarged, never zero.
pub fn fit(width: u32, height: u32, side: u32) -> (u32, u32) {
    let side = side.max(1);
    let longest = width.max(height);
    if longest <= side {
        return (width.max(1), height.max(1));
    }
    let scale = side as f64 / longest as f64;
    let scaled = |v: u32| ((v as f64 * scale).round() as u32).clamp(1, side);
    (scaled(width), scaled(height))
}

/// Whether a decoder's quick preview can stand in for the image in a thumbnail of longest side
/// `want`: at least that large, and the image's shape (an embedded EXIF thumbnail can be a
/// letterboxed 160×120 of a 3:2 photo, or already turned upright).
fn preview_fits(preview: &ImageBuf, info: &ImageInfo, want: u32) -> bool {
    let (pw, ph) = (preview.width() as f64, preview.height() as f64);
    let (w, h) = (info.width as f64, info.height as f64);
    preview.width().max(preview.height()) >= want && ((pw / ph) / (w / h) - 1.0).abs() < 0.02
}

/// The thumbnail of `src`: upright (EXIF orientation applied), 8-bit RGBA with straight alpha,
/// its longest side `side` or the image's own when that is smaller. Uses a decoder's quick
/// preview when it is large enough, the full decode (colour-managed to sRGB) otherwise.
pub fn thumbnail(registry: &Registry, src: &Source, side: u32, cancel: &CancelToken) -> Result<ImageBuf> {
    let info = registry.probe(src)?;
    let want = side.max(1).min(info.width.max(info.height));
    let preview = match registry.preview(src, want, cancel) {
        Ok(Some(p)) if preview_fits(&p, &info, want) => Some(p),
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        _ => None,
    };
    let stored = match preview {
        // An animation's preview is its first frame in the file's own profile space.
        Some(p) if matches!(info.format, FormatId::Gif | FormatId::Webp | FormatId::Png) => {
            info.icc_profile.as_deref().and_then(|icc| image_to_srgb(&p, icc).ok().flatten()).unwrap_or(p)
        }
        Some(p) => p,
        // only the first frame is needed; an animated file's other frames are not decoded
        None => registry.decode_first_frame(src, cancel)?.decoded.image,
    };
    cancel.check()?;
    // shrink first, then turn: turning the small image is the cheap order
    let (w, h) = fit(stored.width(), stored.height(), side);
    let small = iv_ops::apply::resize(&stored, w, h)?;
    let upright = iv_ops::apply::orient(&small, info.orientation)?;
    if upright.format() == PixelFormat::Rgba8 {
        return Ok(upright);
    }
    let rgba = upright.to_rgba8().into_owned();
    ImageBuf::new(upright.width(), upright.height(), PixelFormat::Rgba8, rgba)
}

/// A thumbnail (longest side at most `side`, 8-bit RGBA) made directly from upright,
/// display-ready pixels, without encoding or decoding a file: the same resize and conversion
/// [`thumbnail`] makes once a decoder has produced them.
pub(crate) fn from_pixels(image: ImageBuf, side: u32, cancel: &CancelToken) -> Result<ImageBuf> {
    cancel.check()?;
    let (w, h) = fit(image.width(), image.height(), side);
    let small = iv_ops::apply::resize(&image, w, h)?;
    cancel.check()?;
    if small.format() == PixelFormat::Rgba8 {
        return Ok(small);
    }
    let rgba = small.to_rgba8().into_owned();
    cancel.check()?;
    ImageBuf::new(small.width(), small.height(), PixelFormat::Rgba8, rgba)
}

/// The thumbnail of a file the shell hands over as `reader`, named `name` (its extension helps
/// tell formats without a signature apart; it may be empty). An archive shows its first page.
pub fn thumbnail_of<R: Read + Seek>(
    registry: &Registry,
    mut reader: R,
    name: &str,
    side: u32,
    cancel: &CancelToken,
) -> Result<ImageBuf> {
    let mut head = Vec::with_capacity(8);
    (&mut reader).take(8).read_to_end(&mut head)?;
    reader.seek(std::io::SeekFrom::Start(0))?;
    let src = if crate::archive::is_archive_content(&head) {
        crate::archive::cover(reader)?.ok_or(Error::UnsupportedFormat)?
    } else {
        let mut bytes = Vec::new();
        reader.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(Error::decode("thumbnail", format!("over the {MAX_IMAGE_BYTES}-byte limit")));
        }
        Source::from_bytes(name, bytes)
    };
    cancel.check()?;
    thumbnail(registry, &src, side, cancel)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use iv_codec::{Decoded, Decoder, DecoderInfo, SvgDecoder};

    use super::*;

    fn png(img: image::DynamicImage) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// Left half red, right half blue, `w`×`h`, opaque.
    fn halves(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(w, h, |x, _| {
            if x < w / 2 { image::Rgba([255, 0, 0, 255]) } else { image::Rgba([0, 0, 255, 255]) }
        })
    }

    fn px(img: &ImageBuf, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * img.width() as usize + x as usize) * 4;
        img.data()[i..i + 4].try_into().unwrap()
    }

    fn of(bytes: Vec<u8>, name: &str, side: u32) -> Result<ImageBuf> {
        thumbnail_of(&iv_codec::default_registry(), Cursor::new(bytes), name, side, &CancelToken::never())
    }

    #[test]
    fn fitting_keeps_the_shape_and_never_enlarges() {
        assert_eq!(fit(4000, 3000, 256), (256, 192));
        assert_eq!(fit(3000, 4000, 256), (192, 256));
        assert_eq!(fit(100, 50, 256), (100, 50));
        assert_eq!(fit(10_000, 1, 256), (256, 1), "a sliver keeps one pixel");
        assert_eq!(fit(256, 256, 256), (256, 256));
        assert_eq!(fit(5, 5, 0), (1, 1));
        assert_eq!(provider_clsid_text(), "{d8db828f-95c2-42e9-aeb2-8024b33517f1}");
    }

    #[test]
    fn a_large_image_shrinks_to_the_side_asked_for() {
        let t = of(png(halves(400, 200).into()), "a.png", 100).unwrap();
        assert_eq!((t.width(), t.height(), t.format()), (100, 50, PixelFormat::Rgba8));
        assert_eq!(px(&t, 5, 25), [255, 0, 0, 255]);
        assert_eq!(px(&t, 94, 25), [0, 0, 255, 255]);
        // a small one stays as it is
        let t = of(png(halves(40, 20).into()), "a.png", 256).unwrap();
        assert_eq!((t.width(), t.height()), (40, 20));
    }

    #[test]
    fn alpha_and_deep_colour_come_out_as_8_bit_rgba() {
        let clear = image::RgbaImage::from_fn(64, 64, |x, _| image::Rgba([0, 200, 0, if x < 32 { 0 } else { 255 }]));
        let t = of(png(clear.into()), "a.png", 32).unwrap();
        assert_eq!(px(&t, 2, 16)[3], 0, "transparent stays transparent");
        assert_eq!(px(&t, 29, 16), [0, 200, 0, 255]);

        let deep =
            image::ImageBuffer::<image::Rgba<u16>, _>::from_fn(20, 10, |_, _| image::Rgba([65535, 0, 32896, 65535]));
        let t = of(png(image::DynamicImage::ImageRgba16(deep)), "deep.png", 256).unwrap();
        assert_eq!(t.format(), PixelFormat::Rgba8);
        assert_eq!(px(&t, 3, 3), [255, 0, 128, 255]);
    }

    #[test]
    fn exif_orientation_is_applied() {
        // stored 60 wide and 30 high, red left; orientation 6 shows it turned 90° clockwise
        let mut jpeg = Cursor::new(Vec::new());
        image::DynamicImage::from(halves(60, 30)).to_rgb8().write_to(&mut jpeg, image::ImageFormat::Jpeg).unwrap();
        let turned = iv_codec::exif_edit::jpeg_with_orientation(jpeg.get_ref(), 6).unwrap();
        let t = of(turned, "photo.jpg", 256).unwrap();
        assert_eq!((t.width(), t.height()), (30, 60), "upright");
        let [r, _, b, _] = px(&t, 15, 5);
        assert!(r > 200 && b < 60, "red on top after turning clockwise: {r} {b}");
        let [r, _, b, _] = px(&t, 15, 54);
        assert!(b > 200 && r < 60, "blue below: {r} {b}");
    }

    #[test]
    fn a_format_known_only_by_its_extension_needs_the_name() {
        // TGA has no signature: the name the shell gives decides it
        let mut tga = Cursor::new(Vec::new());
        image::DynamicImage::from(halves(8, 4)).write_to(&mut tga, image::ImageFormat::Tga).unwrap();
        let t = of(tga.get_ref().clone(), "x.tga", 256).unwrap();
        assert_eq!((t.width(), t.height()), (8, 4));
        assert!(of(tga.into_inner(), "", 256).is_err());
    }

    #[test]
    fn an_archive_shows_its_first_page() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default();
        for (name, img) in [("10.png", halves(16, 16)), ("2.png", halves(30, 10))] {
            zip.start_file(name, opts).unwrap();
            std::io::Write::write_all(&mut zip, &png(img.into())).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let t = of(bytes, "comic.cbz", 256).unwrap();
        assert_eq!((t.width(), t.height()), (30, 10), "2.png comes before 10.png");

        let mut empty = zip::ZipWriter::new(Cursor::new(Vec::new()));
        empty.start_file("readme.txt", opts).unwrap();
        assert!(matches!(of(empty.finish().unwrap().into_inner(), "x.cbz", 256), Err(Error::UnsupportedFormat)));
    }

    #[test]
    fn broken_files_fail_without_panicking() {
        let mut bytes = png(halves(64, 64).into());
        bytes.truncate(bytes.len() / 2);
        assert!(of(bytes, "cut.png", 256).is_err());
        assert!(of(b"not an image".to_vec(), "x.png", 256).is_err());
        assert!(of(Vec::new(), "", 256).is_err());
    }

    fn le24(v: u32) -> [u8; 3] {
        let b = v.to_le_bytes();
        [b[0], b[1], b[2]]
    }

    fn riff_chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut c = tag.to_vec();
        c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        c.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            c.push(0);
        }
        c
    }

    fn webp_animation() -> Vec<u8> {
        let (w, h) = (8u32, 6u32);
        let mut body = b"WEBP".to_vec();
        let mut vp8x = vec![0x02 | 0x10, 0, 0, 0];
        vp8x.extend_from_slice(&le24(w - 1));
        vp8x.extend_from_slice(&le24(h - 1));
        body.extend(riff_chunk(b"VP8X", &vp8x));
        body.extend(riff_chunk(b"ANIM", &[0; 6]));
        let frames = [
            halves(w, h),
            image::RgbaImage::from_pixel(w, h, image::Rgba([0, 255, 0, 255])),
            image::RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 255, 255])),
        ];
        for frame in frames {
            let mut still = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(frame).write_to(&mut still, image::ImageFormat::WebP).unwrap();
            let still = still.into_inner();
            let mut anmf = Vec::new();
            anmf.extend_from_slice(&le24(0));
            anmf.extend_from_slice(&le24(0));
            anmf.extend_from_slice(&le24(w - 1));
            anmf.extend_from_slice(&le24(h - 1));
            anmf.extend_from_slice(&le24(50));
            anmf.push(0b10);
            anmf.extend_from_slice(&still[12..]);
            body.extend(riff_chunk(b"ANMF", &anmf));
        }
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    fn animated_containers() -> Vec<(&'static str, Vec<u8>)> {
        let gif = {
            let mut out = Vec::new();
            {
                let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
                enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
                for c in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
                    enc.encode_frame(image::Frame::new(image::RgbaImage::from_pixel(8, 6, image::Rgba(c)))).unwrap();
                }
            }
            out
        };
        let apng = {
            let mut out = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut out, 8, 6);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_animated(3, 0).unwrap();
                let mut writer = enc.write_header().unwrap();
                for c in [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]] {
                    writer.set_frame_delay(50, 1000).unwrap();
                    writer.write_image_data(image::RgbaImage::from_pixel(8, 6, image::Rgba(c)).as_raw()).unwrap();
                }
                writer.finish().unwrap();
            }
            out
        };
        vec![("anim.gif", gif), ("anim.webp", webp_animation()), ("anim.png", apng)]
    }

    #[test]
    fn animated_thumbnails_match_the_full_decode_first_frame() {
        let reg = iv_codec::default_registry();
        for (name, bytes) in animated_containers() {
            let src = Source::from_bytes(name, bytes.clone());
            let full = reg.decode(&src, &CancelToken::never()).unwrap();
            let first = full.animation.as_ref().expect(name).frames[0].image.clone();
            assert_eq!(full.image.data(), first.data(), "{name}: still image is frame 0");
            let t = thumbnail_of(&reg, Cursor::new(bytes), name, 256, &CancelToken::never()).unwrap();
            assert_eq!((t.width(), t.height()), (8, 6), "{name}");
            assert_eq!(t.data(), first.data(), "{name}: thumbnail uses animation frame 0");
        }
    }

    /// A decoder that wraps the real SVG decoder and records whether the full decode was asked
    /// for (it fails instead of rendering the full raster).
    struct SpySvg {
        inner: SvgDecoder,
        info: DecoderInfo,
        decodes: Arc<AtomicUsize>,
    }

    impl Decoder for SpySvg {
        fn info(&self) -> &DecoderInfo {
            &self.info
        }

        fn probe(&self, src: &Source, format: FormatId) -> Result<ImageInfo> {
            self.inner.probe(src, format)
        }

        fn preview(
            &self,
            src: &Source,
            format: FormatId,
            target_side: u32,
            cancel: &CancelToken,
        ) -> Result<Option<ImageBuf>> {
            self.inner.preview(src, format, target_side, cancel)
        }

        fn decode(&self, _: &Source, _: FormatId, _: &CancelToken) -> Result<Decoded> {
            self.decodes.fetch_add(1, Ordering::SeqCst);
            Err(Error::decode("svg-spy", "full decode must not run for a thumbnail"))
        }
    }

    #[test]
    fn a_big_svg_thumbnail_uses_the_preview_and_never_decodes_the_full_raster() {
        let decodes = Arc::new(AtomicUsize::new(0));
        let mut reg = iv_codec::default_registry();
        reg.register(Arc::new(SpySvg {
            inner: SvgDecoder::default(),
            info: DecoderInfo { id: "svg-spy", name: "svg-spy", formats: &[FormatId::Svg], priority: 101 },
            decodes: decodes.clone(),
        }));
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10000" height="10000">
            <rect x="0" y="0" width="5000" height="10000" fill="#ff0000"/>
            <rect x="5000" y="0" width="5000" height="10000" fill="#0000ff"/>
        </svg>"##;
        let src = Source::from_bytes("big.svg", svg.to_vec());
        let t = thumbnail(&reg, &src, 256, &CancelToken::never()).unwrap();
        assert_eq!((t.width(), t.height(), t.format()), (256, 256, PixelFormat::Rgba8));
        assert_eq!(px(&t, 64, 128), [255, 0, 0, 255]);
        assert_eq!(px(&t, 192, 128), [0, 0, 255, 255]);
        assert_eq!(decodes.load(Ordering::SeqCst), 0, "the full 8192x8192 raster was not rendered");
    }

    #[test]
    fn a_broken_svg_thumbnail_fails_without_panicking() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><rect></svg>";
        assert!(of(svg.to_vec(), "bad.svg", 256).is_err());
    }
}
