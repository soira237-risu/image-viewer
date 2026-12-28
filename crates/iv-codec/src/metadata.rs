//! Metadata the viewer shows but never needs for the picture: PNG text chunks (where AI image
//! generators keep the prompt and settings), WebP and JPEG EXIF / XMP, JPEG comments, the common
//! EXIF fields in a readable form, the ICC profile's description, whether the picture is HDR,
//! and what an AI generator recorded ([`crate::ai_meta`]).
//!
//! Read on demand for one file ([`crate::Registry::metadata`]), never while probing or decoding.

use std::sync::Arc;

use exif::{Context, In, Tag, Value};
use iv_core::{FormatId, ImageBuf, ImageInfo, Source};

use crate::ai_meta::{self, AiMeta};
use crate::inflate::zlib_decompress;
use crate::stream::SourceStream;

/// Longest text chunk, comment or XMP packet read (a PNG chunk may claim up to 2 GB).
pub const MAX_CHUNK: usize = 16 << 20;
/// Most bytes a compressed text chunk inflates to.
pub const MAX_INFLATED: usize = 16 << 20;
/// Largest file read whole for its metadata (PNG, JPEG, WebP, AVIF keep it in the first bytes
/// or in chunks spread through the file).
const MAX_FILE: u64 = 1 << 30;
/// The PNG iTXt keyword that holds XMP.
const PNG_XMP_KEY: &str = "XML:com.adobe.xmp";
/// What starts a JPEG APP1 segment holding XMP.
const JPEG_XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Where a text entry was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextOrigin {
    /// PNG `tEXt` (Latin-1, or UTF-8 as many programs write it).
    PngText,
    /// PNG `zTXt` (compressed).
    PngZtxt,
    /// PNG `iTXt` (UTF-8, perhaps compressed).
    PngItxt,
    /// A JPEG `COM` segment.
    JpegComment,
    /// A text field of the EXIF block (`UserComment`, `ImageDescription`, `XPComment`).
    Exif,
    /// Hidden in the pixels' lowest bits (NovelAI's and the WebUI extension's "stealth" info).
    Stealth,
}

impl TextOrigin {
    pub fn name(self) -> &'static str {
        match self {
            TextOrigin::PngText => "PNG tEXt",
            TextOrigin::PngZtxt => "PNG zTXt",
            TextOrigin::PngItxt => "PNG iTXt",
            TextOrigin::JpegComment => "JPEG COM",
            TextOrigin::Exif => "EXIF",
            TextOrigin::Stealth => "Stealth LSB",
        }
    }
}

/// A text entry stored in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEntry {
    pub key: String,
    pub value: String,
    pub origin: TextOrigin,
}

impl TextEntry {
    pub fn new(key: impl Into<String>, value: impl Into<String>, origin: TextOrigin) -> Self {
        Self { key: key.into(), value: value.into(), origin }
    }

    /// The value as shown: JSON (such as NovelAI's `Comment`) pretty-printed, anything else as
    /// stored.
    pub fn display_value(&self) -> String {
        crate::json::pretty_json(&self.value).unwrap_or_else(|| self.value.clone())
    }
}

/// The EXIF fields shown, in the order they are listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExifField {
    Make,
    Model,
    Lens,
    DateTaken,
    Exposure,
    FNumber,
    Iso,
    FocalLength,
    Software,
    Artist,
    Copyright,
    Gps,
    Altitude,
}

impl ExifField {
    pub const ALL: [ExifField; 13] = [
        ExifField::Make,
        ExifField::Model,
        ExifField::Lens,
        ExifField::DateTaken,
        ExifField::Exposure,
        ExifField::FNumber,
        ExifField::Iso,
        ExifField::FocalLength,
        ExifField::Software,
        ExifField::Artist,
        ExifField::Copyright,
        ExifField::Gps,
        ExifField::Altitude,
    ];

    /// The field's name in English (the command line and tests; the viewer has its own words
    /// for each language).
    pub fn name(self) -> &'static str {
        match self {
            ExifField::Make => "Camera make",
            ExifField::Model => "Camera model",
            ExifField::Lens => "Lens",
            ExifField::DateTaken => "Date taken",
            ExifField::Exposure => "Exposure",
            ExifField::FNumber => "F-number",
            ExifField::Iso => "ISO",
            ExifField::FocalLength => "Focal length",
            ExifField::Software => "Software",
            ExifField::Artist => "Artist",
            ExifField::Copyright => "Copyright",
            ExifField::Gps => "GPS",
            ExifField::Altitude => "Altitude",
        }
    }
}

/// How a picture holds light beyond SDR white.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrKind {
    /// PQ (SMPTE ST 2084) code points: PNG `cICP`, AVIF `nclx`.
    Pq,
    /// HLG (ARIB STD-B67) code points.
    Hlg,
    /// An SDR picture with a gain map (Ultra HDR JPEG, ISO 21496-1).
    GainMap,
    /// Floating-point pixels (OpenEXR, Radiance HDR, float TIFF).
    Float,
}

impl HdrKind {
    pub fn name(self) -> &'static str {
        match self {
            HdrKind::Pq => "HDR (PQ)",
            HdrKind::Hlg => "HDR (HLG)",
            HdrKind::GainMap => "Ultra HDR (gain map)",
            HdrKind::Float => "HDR (floating point)",
        }
    }
}

/// What a container holds besides the picture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Container {
    /// Text entries in file order.
    pub text: Vec<TextEntry>,
    /// The XMP packet (XML).
    pub xmp: Option<String>,
    /// The raw EXIF block (TIFF structure) the container keeps, where it is not in the probe.
    pub exif: Option<Vec<u8>>,
    /// The PNG's `cICP` transfer, or the AVIF's / JPEG's HDR rendition.
    pub hdr: Option<HdrKind>,
    /// A WebP whose image is lossless (`VP8L`) or carries a lossless `ALPH` chunk on a lossy
    /// `VP8 ` frame: in both cases the alpha channel's lowest bits survive.
    pub lossless: bool,
}

impl Container {
    fn add_xmp(&mut self, packet: &[u8]) {
        if self.xmp.is_none() {
            let xml = String::from_utf8_lossy(packet);
            let xml = xml.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            if !xml.is_empty() {
                self.xmp = Some(xml.to_string());
            }
        }
    }
}

/// Everything known about one file beyond its pixels.
#[derive(Clone, Debug)]
pub struct Metadata {
    pub info: ImageInfo,
    /// Size of the encoded file in bytes.
    pub file_size: Option<u64>,
    /// The common EXIF fields that are present, readable (`1/250 s`, `f/2.8`), in
    /// [`ExifField::ALL`] order.
    pub exif: Vec<(ExifField, String)>,
    /// The ICC profile's description (`Display P3`), when it has one.
    pub icc_description: Option<String>,
    pub hdr: Option<HdrKind>,
    /// Text entries in file order, then EXIF's text fields, then a stealth payload.
    pub text: Vec<TextEntry>,
    pub xmp: Option<String>,
    /// What an AI image generator recorded, when it did.
    pub ai: Option<AiMeta>,
}

impl Metadata {
    /// Puts together what probing found and what the container holds besides the picture:
    /// the EXIF fields, the profile's name, the AI generator's settings. Stealth metadata is
    /// read from `pixels` (the stored pixels of the first frame) when the container has no AI
    /// metadata; `decode` makes them when they were not handed in and could hold it.
    pub fn build(
        info: ImageInfo,
        file_size: Option<u64>,
        mut container: Container,
        pixels: Option<&ImageBuf>,
        decode: impl FnOnce() -> Option<ImageBuf>,
    ) -> Self {
        let raw_exif = container.exif.take().map(Arc::<[u8]>::from).or_else(|| info.exif.clone());
        let exif_parsed = raw_exif.as_deref().and_then(crate::builtin::exif::parse);
        let exif = exif_parsed.as_ref().map(exif_fields_of).unwrap_or_default();
        container.text.extend(exif_parsed.as_ref().map(exif_texts).unwrap_or_default());
        let icc_description = info.icc_profile.as_deref().and_then(icc_description);
        let hdr = container.hdr.or_else(|| {
            (info.bits_per_channel >= 32 || matches!(info.format, FormatId::OpenExr | FormatId::Hdr))
                .then_some(HdrKind::Float)
        });
        let mut ai = ai_meta::from_container(&container.text, container.xmp.as_deref());
        if ai.is_none() && ai_meta::stealth_possible(&info, container.lossless) {
            let decoded;
            let pixels = match pixels {
                Some(p) => Some(p),
                None if info.has_alpha => {
                    decoded = decode();
                    decoded.as_ref()
                }
                None => None,
            };
            if let Some(payload) = pixels.and_then(ai_meta::read_stealth) {
                ai = ai_meta::from_stealth(&payload);
                container.text.push(TextEntry::new(payload.magic, payload.text, TextOrigin::Stealth));
            }
        }
        Self { info, file_size, exif, icc_description, hdr, text: container.text, xmp: container.xmp, ai }
    }
}

/// Reads the text entries, XMP, EXIF and HDR description of `src`, a `format` file. PNG (and
/// APNG), JPEG and WebP keep text in chunks or segments; AVIF says whether it is HDR. A damaged
/// or cut-off file gives what was read before the damage.
pub fn read_container(src: &Source, format: FormatId) -> Container {
    let mut out = Container::default();
    if !matches!(format, FormatId::Png | FormatId::Jpeg | FormatId::Webp | FormatId::Avif) {
        return out;
    }
    let Some(mut stream) = SourceStream::open(src) else { return out };
    if stream.file_len() > MAX_FILE {
        return out;
    }
    match format {
        FormatId::Png => png(&mut stream, &mut out),
        FormatId::Jpeg => {
            jpeg(&mut stream, &mut out);
            let file_len = stream.file_len();
            if crate::ultrahdr::has_gain_map_stream(&mut stream, file_len) {
                out.hdr = Some(HdrKind::GainMap);
            }
        }
        FormatId::Webp => webp(&mut stream, &mut out),
        _ => {
            out.hdr = crate::builtin::avif::hdr_cicp_stream(&mut stream).and_then(|c| hdr_of_transfer(c.transfer));
        }
    }
    out
}

fn hdr_of_transfer(transfer: u8) -> Option<HdrKind> {
    match transfer {
        crate::cicp::TRANSFER_PQ => Some(HdrKind::Pq),
        crate::cicp::TRANSFER_HLG => Some(HdrKind::Hlg),
        _ => None,
    }
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// PNG: every chunk, before and after the image data, skipping everything but text, `eXIf` and
/// `cICP`.
fn png(stream: &mut SourceStream, out: &mut Container) {
    let mut signature = [0u8; 8];
    if !stream.read_exact(&mut signature) || &signature != PNG_SIGNATURE {
        return;
    }
    loop {
        let mut head = [0u8; 8];
        if !stream.read_exact(&mut head) {
            return;
        }
        let len = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let kind: [u8; 4] = [head[4], head[5], head[6], head[7]];
        if &kind == b"IEND" {
            return;
        }
        // Like a whole-file slice: a chunk that runs past the end stops the walk before it is
        // looked at, preserving whatever was read before the cut.
        let Some(data_end) = stream.pos().checked_add(len) else { return };
        if data_end > stream.file_len() {
            return;
        }
        let interesting = match &kind {
            b"tEXt" | b"zTXt" | b"iTXt" => len <= MAX_CHUNK as u64,
            b"eXIf" => out.exif.is_none() && len <= MAX_CHUNK as u64,
            b"cICP" => len == 4,
            _ => false,
        };
        if interesting {
            let Some(data) = stream.read_vec(len, MAX_CHUNK) else { return };
            match &kind {
                b"tEXt" | b"zTXt" | b"iTXt" => {
                    if let Some(entry) = png_text(&kind, &data) {
                        if entry.key == PNG_XMP_KEY {
                            out.add_xmp(entry.value.as_bytes());
                        } else {
                            out.text.push(entry);
                        }
                    }
                }
                b"eXIf" => out.exif = Some(data),
                b"cICP" => out.hdr = hdr_of_transfer(data[1]),
                _ => {}
            }
            // the CRC (a missing one only ends the walk at the next header)
            if !stream.skip(4) {
                return;
            }
        } else {
            let Some(total) = len.checked_add(4) else { return };
            if !stream.skip(total) {
                return;
            }
        }
    }
}

/// One text chunk's keyword and text: `tEXt` (plain), `zTXt` (compressed) or `iTXt` (UTF-8,
/// perhaps compressed, with a language tag and a translated keyword). `None` when it is
/// malformed or compressed in a way PNG does not define.
pub fn png_text(kind: &[u8; 4], data: &[u8]) -> Option<TextEntry> {
    let (key, rest) = split_nul(data)?;
    let key = latin1(key);
    let (value, origin) = match kind {
        b"tEXt" => (text(rest), TextOrigin::PngText),
        b"zTXt" => {
            let (&method, z) = rest.split_first()?;
            if method != 0 {
                return None;
            }
            (text(&zlib_decompress(z, MAX_INFLATED).ok()?), TextOrigin::PngZtxt)
        }
        b"iTXt" => {
            let (&compressed, rest) = rest.split_first()?;
            let (&method, rest) = rest.split_first()?;
            let (_language, rest) = split_nul(rest)?;
            let (_translated, rest) = split_nul(rest)?;
            let value = match compressed {
                0 => String::from_utf8_lossy(rest).into_owned(),
                _ if method == 0 => String::from_utf8_lossy(&zlib_decompress(rest, MAX_INFLATED).ok()?).into_owned(),
                _ => return None,
            };
            (value, TextOrigin::PngItxt)
        }
        _ => return None,
    };
    Some(TextEntry { key, value, origin })
}

fn split_nul(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = b.iter().position(|&c| c == 0)?;
    Some((&b[..at], &b[at + 1..]))
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

/// `tEXt`, `zTXt` and JPEG comments are Latin-1 by the specifications, but many programs write
/// UTF-8 there (non-English prompts): UTF-8 when the bytes are valid UTF-8, else Latin-1.
fn text(b: &[u8]) -> String {
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => latin1(b),
    }
}

/// JPEG: the segments before the image data; EXIF and XMP in APP1, comments in COM.
fn jpeg(stream: &mut SourceStream, out: &mut Container) {
    let mut signature = [0u8; 2];
    if !stream.read_exact(&mut signature) || signature != [0xFF, 0xD8] {
        return;
    }
    loop {
        let Some(byte) = stream.read_u8() else { return };
        if byte != 0xFF {
            return;
        }
        // fill bytes before a marker
        let marker = loop {
            let Some(b) = stream.read_u8() else { return };
            if b != 0xFF {
                break b;
            }
        };
        match marker {
            // start of scan, end of image: no metadata segments after these
            0xDA | 0xD9 => return,
            // markers without a length
            0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }
        let mut l = [0u8; 2];
        if !stream.read_exact(&mut l) {
            return;
        }
        let len = usize::from(u16::from_be_bytes(l));
        if len < 2 {
            return;
        }
        let body_len = len - 2;
        match marker {
            0xE1 => {
                let Some(body) = stream.read_vec(body_len as u64, usize::from(u16::MAX)) else { return };
                if let Some(packet) = body.strip_prefix(JPEG_XMP) {
                    out.add_xmp(packet);
                } else if let Some(tiff) = body.strip_prefix(b"Exif\0\0")
                    && out.exif.is_none()
                {
                    out.exif = Some(tiff.to_vec());
                }
            }
            0xFE => {
                let Some(body) = stream.read_vec(body_len as u64, usize::from(u16::MAX)) else { return };
                let value = text(&body).trim_end_matches('\0').to_string();
                if !value.trim().is_empty() {
                    out.text.push(TextEntry::new("Comment", value, TextOrigin::JpegComment));
                }
            }
            _ => {
                if !stream.skip(body_len as u64) {
                    return;
                }
            }
        }
    }
}

/// WebP: the RIFF chunks; EXIF in `EXIF`, XMP in `XMP `, and whether the image is lossless.
fn webp(stream: &mut SourceStream, out: &mut Container) {
    let mut head = [0u8; 12];
    if !stream.read_exact(&mut head) || &head[..4] != b"RIFF" || &head[8..12] != b"WEBP" {
        return;
    }
    loop {
        let mut c = [0u8; 8];
        if !stream.read_exact(&mut c) {
            return;
        }
        let tag: [u8; 4] = [c[0], c[1], c[2], c[3]];
        let len = u64::from(u32::from_le_bytes([c[4], c[5], c[6], c[7]]));
        let Some(data_end) = stream.pos().checked_add(len) else { return };
        if data_end > stream.file_len() {
            return;
        }
        let interesting = match &tag {
            b"XMP " => len <= MAX_CHUNK as u64,
            b"EXIF" => len <= MAX_CHUNK as u64 && out.exif.is_none(),
            _ => false,
        };
        if interesting {
            let Some(body) = stream.read_vec(len, MAX_CHUNK) else { return };
            match &tag {
                b"XMP " => out.add_xmp(&body),
                b"EXIF" => {
                    // some writers keep the JPEG APP1 prefix
                    out.exif = Some(body.strip_prefix(b"Exif\0\0").unwrap_or(&body).to_vec());
                }
                _ => {}
            }
            // chunks are padded to an even length
            if len & 1 != 0 && !stream.skip(1) {
                return;
            }
        } else {
            // Both lossless WebP (`VP8L`) and lossy WebP with an `ALPH` chunk store the alpha
            // channel losslessly, so alpha-channel stealth metadata (`stealth_pngcomp`) survives.
            if matches!(&tag, b"VP8L" | b"ALPH") {
                out.lossless = true;
            }
            // chunks are padded to an even length
            if !stream.skip(len + (len & 1)) {
                return;
            }
        }
    }
}

/// The common EXIF fields of a raw EXIF block (TIFF structure), readable, in
/// [`ExifField::ALL`] order. Empty when the block does not parse.
pub fn exif_fields(raw: &[u8]) -> Vec<(ExifField, String)> {
    crate::builtin::exif::parse(raw).as_ref().map(exif_fields_of).unwrap_or_default()
}

fn exif_fields_of(exif: &exif::Exif) -> Vec<(ExifField, String)> {
    ExifField::ALL.into_iter().filter_map(|f| exif_value(exif, f).map(|v| (f, v))).collect()
}

/// EXIF's free text fields, where AI generators (and NovelAI's WebP) keep their parameters.
fn exif_texts(exif: &exif::Exif) -> Vec<TextEntry> {
    let mut out = Vec::new();
    let mut add = |key: &str, value: Option<String>| {
        if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
            out.push(TextEntry::new(key, v, TextOrigin::Exif));
        }
    };
    let get = |tag| exif.get_field(tag, In::PRIMARY).map(|f| &f.value);
    add("ImageDescription", get(Tag::ImageDescription).and_then(ascii));
    add("UserComment", get(Tag::UserComment).and_then(user_comment));
    // Windows' XPComment: UTF-16LE bytes
    let xp = |id| match get(Tag(Context::Tiff, id)) {
        Some(Value::Byte(b)) | Some(Value::Undefined(b, _)) => Some(utf16(b, false)),
        _ => None,
    };
    add("XPComment", xp(0x9C9C));
    add("XPTitle", xp(0x9C9B));
    out
}

/// `UserComment`: an 8-byte character code, then the text. A1111 writes `UNICODE` with
/// UTF-16 (big-endian by the standard; some write little-endian, told apart by where the zero
/// bytes of ASCII fall); writers that skip the code put the text straight in.
fn user_comment(v: &Value) -> Option<String> {
    let Value::Undefined(b, _) = v else { return ascii(v) };
    let s = match b.get(..8) {
        Some(b"UNICODE\0") => {
            let body = &b[8..];
            let zero_even = body.iter().step_by(2).filter(|&&c| c == 0).count();
            let zero_odd = body.iter().skip(1).step_by(2).filter(|&&c| c == 0).count();
            utf16(body, zero_even >= zero_odd)
        }
        Some(b"ASCII\0\0\0") | Some(b"\0\0\0\0\0\0\0\0") | Some(b"JIS\0\0\0\0\0") => text(&b[8..]),
        _ => text(b),
    };
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_string())
}

fn utf16(b: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| if big_endian { u16::from_be_bytes(c) } else { u16::from_le_bytes(c) })
        .collect();
    String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
}

fn exif_value(exif: &exif::Exif, field: ExifField) -> Option<String> {
    let get = |tag| exif.get_field(tag, In::PRIMARY).map(|f| &f.value);
    let ascii = |tag| get(tag).and_then(ascii);
    let rational = |tag, i| get(tag).and_then(|v| rational(v, i));
    let uint = |tag| get(tag).and_then(|v| v.get_uint(0));
    match field {
        ExifField::Make => ascii(Tag::Make),
        ExifField::Model => ascii(Tag::Model),
        ExifField::Lens => {
            let model = ascii(Tag::LensModel)?;
            match ascii(Tag::LensMake) {
                // "Canon" + "Canon EF 50mm" stays "Canon EF 50mm"
                Some(make) if !model.to_lowercase().starts_with(&make.to_lowercase()) => {
                    Some(format!("{make} {model}"))
                }
                _ => Some(model),
            }
        }
        ExifField::DateTaken => {
            let (date, offset) = [
                (Tag::DateTimeOriginal, Tag::OffsetTimeOriginal),
                (Tag::DateTimeDigitized, Tag::OffsetTimeDigitized),
                (Tag::DateTime, Tag::OffsetTime),
            ]
            .into_iter()
            .find_map(|(d, o)| Some((ascii(d)?, ascii(o))))?;
            Some(match offset {
                Some(o) => format!("{} {o}", exif_date(&date)),
                None => exif_date(&date),
            })
        }
        ExifField::Exposure => exposure(get(Tag::ExposureTime)?),
        ExifField::FNumber => rational(Tag::FNumber, 0).filter(|v| *v > 0.0).map(|v| format!("f/{}", number(v, 1))),
        ExifField::Iso => uint(Tag::PhotographicSensitivity).filter(|v| *v > 0).map(|v| format!("ISO {v}")),
        ExifField::FocalLength => {
            let mm = rational(Tag::FocalLength, 0).filter(|v| *v > 0.0)?;
            let full_frame = uint(Tag::FocalLengthIn35mmFilm).filter(|v| *v > 0);
            Some(match full_frame {
                Some(ff) if (f64::from(ff) - mm).abs() >= 0.5 => format!("{} mm (35 mm: {ff} mm)", number(mm, 1)),
                _ => format!("{} mm", number(mm, 1)),
            })
        }
        ExifField::Software => ascii(Tag::Software),
        ExifField::Artist => ascii(Tag::Artist),
        ExifField::Copyright => ascii(Tag::Copyright),
        ExifField::Gps => {
            let lat = degrees(get(Tag::GPSLatitude)?)?;
            let lon = degrees(get(Tag::GPSLongitude)?)?;
            let lat_ref = ascii(Tag::GPSLatitudeRef).unwrap_or_else(|| "N".into());
            let lon_ref = ascii(Tag::GPSLongitudeRef).unwrap_or_else(|| "E".into());
            Some(format!("{lat:.6}° {lat_ref}, {lon:.6}° {lon_ref}"))
        }
        ExifField::Altitude => {
            let m = rational(Tag::GPSAltitude, 0)?;
            // reference 1: below sea level
            let below = matches!(get(Tag::GPSAltitudeRef), Some(Value::Byte(b)) if b.first() == Some(&1));
            Some(format!("{} m", number(if below { -m } else { m }, 1)))
        }
    }
}

/// An ASCII value without its padding; `None` when empty.
fn ascii(v: &Value) -> Option<String> {
    let Value::Ascii(parts) = v else { return None };
    let s = parts.iter().map(|p| text(p)).collect::<Vec<_>>().join(" ");
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_string())
}

fn rational(v: &Value, i: usize) -> Option<f64> {
    match v {
        Value::Rational(r) => r.get(i).filter(|r| r.denom != 0).map(|r| f64::from(r.num) / f64::from(r.denom)),
        Value::SRational(r) => r.get(i).filter(|r| r.denom != 0).map(|r| f64::from(r.num) / f64::from(r.denom)),
        _ => None,
    }
}

/// `v` with at most `decimals` decimals and no trailing zeros: 2.8, 16, 4.3.
pub fn number(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// `2024:05:01 12:34:56` as `2024-05-01 12:34:56`.
fn exif_date(s: &str) -> String {
    match (s.get(..10), s.get(10..)) {
        (Some(date), Some(time)) if date.as_bytes()[4] == b':' && date.as_bytes()[7] == b':' => {
            format!("{}{time}", date.replace(':', "-"))
        }
        _ => s.to_string(),
    }
}

/// `1/250 s` for short exposures, `2.5 s` for long ones.
fn exposure(v: &Value) -> Option<String> {
    let t = rational(v, 0).filter(|t| *t > 0.0)?;
    if t < 1.0 {
        let n = 1.0 / t;
        if (n - n.round()).abs() <= 0.01 * n {
            return Some(format!("1/{} s", n.round()));
        }
        return Some(format!("{} s", number(t, 3)));
    }
    Some(format!("{} s", number(t, 1)))
}

/// Degrees, minutes, seconds as decimal degrees.
fn degrees(v: &Value) -> Option<f64> {
    let d = rational(v, 0)?;
    let m = rational(v, 1).unwrap_or(0.0);
    let s = rational(v, 2).unwrap_or(0.0);
    Some(d + m / 60.0 + s / 3600.0)
}

/// The description an ICC profile gives itself (its `desc` tag): `textDescriptionType` (v2),
/// `multiLocalizedUnicodeType` (v4, the English entry if there is one) or `textType`.
pub fn icc_description(icc: &[u8]) -> Option<String> {
    let count = be32(icc, 128)? as usize;
    let entry = (0..count.min(1024)).map(|i| 132 + i * 12).find(|&at| icc.get(at..at + 4) == Some(b"desc"))?;
    let offset = be32(icc, entry + 4)? as usize;
    let size = be32(icc, entry + 8)? as usize;
    let tag = icc.get(offset..offset.checked_add(size)?)?;
    let s = match tag.get(..4)? {
        b"desc" => {
            let n = be32(tag, 8)? as usize;
            text(tag.get(12..12usize.checked_add(n)?)?)
        }
        b"mluc" => {
            let records = be32(tag, 8)? as usize;
            let record_size = be32(tag, 12)? as usize;
            let record = |i: usize| 16 + i * record_size;
            let english = (0..records.min(256)).find(|&i| tag.get(record(i)..record(i) + 2) == Some(b"en"));
            let at = record(english.unwrap_or(0));
            let len = be32(tag, at + 4)? as usize;
            let off = be32(tag, at + 8)? as usize;
            let units: Vec<u16> = tag
                .get(off..off.checked_add(len)?)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_be_bytes(c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        b"text" => text(tag.get(8..)?),
        _ => return None,
    };
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_numbers() {
        assert_eq!(number(2.8, 1), "2.8");
        assert_eq!(number(16.0, 1), "16");
        assert_eq!(number(4.25, 1), "4.2");
        assert_eq!(exif_date("2024:05:01 12:34:56"), "2024-05-01 12:34:56");
        assert_eq!(exif_date("garbage"), "garbage");
        let r = |num, denom| Value::Rational(vec![exif::Rational { num, denom }]);
        assert_eq!(exposure(&r(1, 250)).unwrap(), "1/250 s");
        assert_eq!(exposure(&r(10, 2500)).unwrap(), "1/250 s");
        assert_eq!(exposure(&r(3, 10)).unwrap(), "0.3 s");
        assert_eq!(exposure(&r(5, 2)).unwrap(), "2.5 s");
        assert_eq!(exposure(&r(0, 1)), None);
        assert_eq!(exposure(&r(1, 0)), None);
    }

    #[test]
    fn user_comments_in_every_encoding() {
        let uc = |b: &[u8]| user_comment(&Value::Undefined(b.to_vec(), 0));
        let mut be = b"UNICODE\0".to_vec();
        be.extend("1girl, 한글".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(uc(&be).as_deref(), Some("1girl, 한글"));
        let mut le = b"UNICODE\0".to_vec();
        le.extend("Steps: 20".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(uc(&le).as_deref(), Some("Steps: 20"));
        assert_eq!(uc(b"ASCII\0\0\0hello\0").as_deref(), Some("hello"));
        assert_eq!(uc(b"{\"prompt\":\"x\"}").as_deref(), Some("{\"prompt\":\"x\"}"));
        assert_eq!(uc(b"\0\0\0\0\0\0\0\0"), None);
    }

    /// An ICC profile with only a header and a `desc` tag.
    fn icc_with(tag: &[u8]) -> Vec<u8> {
        let mut icc = vec![0u8; 128];
        icc.extend_from_slice(&1u32.to_be_bytes());
        icc.extend_from_slice(b"desc");
        icc.extend_from_slice(&144u32.to_be_bytes());
        icc.extend_from_slice(&(tag.len() as u32).to_be_bytes());
        icc.extend_from_slice(tag);
        icc
    }

    #[test]
    fn icc_descriptions_of_both_profile_versions() {
        // v2 textDescriptionType
        let mut desc = b"desc\0\0\0\0".to_vec();
        desc.extend_from_slice(&14u32.to_be_bytes());
        desc.extend_from_slice(b"sRGB IEC61966\0");
        assert_eq!(icc_description(&icc_with(&desc)).as_deref(), Some("sRGB IEC61966"));
        // v4 multiLocalizedUnicodeType: the English record wins over the first one
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
        let (ko, en) = (utf16("디스플레이"), utf16("Display P3"));
        let mut mluc = b"mluc\0\0\0\0".to_vec();
        mluc.extend_from_slice(&2u32.to_be_bytes());
        mluc.extend_from_slice(&12u32.to_be_bytes());
        let first = 16 + 2 * 12;
        for (lang, text, off) in [(b"koKR", &ko, first), (b"enUS", &en, first + ko.len())] {
            mluc.extend_from_slice(lang);
            mluc.extend_from_slice(&(text.len() as u32).to_be_bytes());
            mluc.extend_from_slice(&(off as u32).to_be_bytes());
        }
        mluc.extend_from_slice(&ko);
        mluc.extend_from_slice(&en);
        assert_eq!(icc_description(&icc_with(&mluc)).as_deref(), Some("Display P3"));
        // damaged or missing
        assert_eq!(icc_description(&icc_with(b"desc\0\0\0\0\xff\xff\xff\xff")), None);
        assert_eq!(icc_description(&[0u8; 64]), None);
        assert_eq!(icc_description(&icc_with(b"XYZ \0\0\0\0")), None);
    }

    #[test]
    fn png_text_chunks_and_their_damage() {
        let t = |k: &[u8; 4], d: &[u8]| png_text(k, d).map(|e| (e.key, e.value));
        assert_eq!(t(b"tEXt", b"Title\0caf\xe9"), Some(("Title".into(), "café".into())));
        assert_eq!(png_text(b"tEXt", "Title\0카페".as_bytes()).unwrap().value, "카페");
        assert_eq!(png_text(b"tEXt", b"no separator"), None);
        assert_eq!(png_text(b"zTXt", b"Key\0\x01junk"), None, "unknown compression method");
        assert_eq!(png_text(b"zTXt", b"Key\0\0not zlib"), None);
        assert_eq!(png_text(b"iTXt", b"Key\0\0\0en\0"), None, "missing translated keyword");
        assert_eq!(png_text(b"iTXt", b"Key\0\0\0\0\0text").unwrap().value, "text");
        assert_eq!(png_text(b"iTXt", b"Key\0\0\0\0\0text").unwrap().origin, TextOrigin::PngItxt);
    }

    #[test]
    fn a_cut_off_file_keeps_what_came_before_the_cut() {
        let mut png = PNG_SIGNATURE.to_vec();
        for (kind, data) in [(&b"tEXt"[..], &b"A\0one"[..]), (b"tEXt", b"B\0two")] {
            png.extend_from_slice(&(data.len() as u32).to_be_bytes());
            png.extend_from_slice(kind);
            png.extend_from_slice(data);
            png.extend_from_slice(&[0; 4]);
        }
        png.truncate(png.len() - 6);
        let got = read_container(&Source::from_bytes("a.png", png), FormatId::Png);
        assert_eq!(got.text, vec![TextEntry::new("A", "one", TextOrigin::PngText)]);
        // a format without text chunks, and data that is not what the format says
        let none = read_container(&Source::from_bytes("a.gif", b"GIF89a".to_vec()), FormatId::Gif);
        assert_eq!(none, Container::default());
        let junk = read_container(&Source::from_bytes("a.jpg", b"not a jpeg".to_vec()), FormatId::Jpeg);
        assert_eq!(junk, Container::default());
        let junk =
            read_container(&Source::from_bytes("a.webp", b"RIFF\0\0\0\0WEBPVP8L\xff\xff".to_vec()), FormatId::Webp);
        assert_eq!(junk, Container::default());
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(data);
        c.extend_from_slice(&[0; 4]);
        c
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

    fn riff_webp(body: Vec<u8>) -> Vec<u8> {
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn read_from_file(name: &str, bytes: &[u8], format: FormatId) -> Container {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let got = read_container(&Source::from_path(&path), format);
        assert_eq!(got, read_container(&Source::from_bytes(name, bytes.to_vec()), format));
        got
    }

    #[test]
    fn png_chunks_before_and_after_idat_are_read_from_memory_and_file() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(png_chunk(b"tEXt", b"Before\0one"));
        png.extend(png_chunk(b"IDAT", &vec![0x5a; 512 * 1024]));
        png.extend(png_chunk(b"tEXt", b"After\0two"));
        png.extend(png_chunk(b"eXIf", b"II*\0\x08\0\0\0\0\0\0\0\0\0"));
        png.extend(png_chunk(b"cICP", &[9, 16, 0, 1]));
        png.extend(png_chunk(b"IEND", b""));
        for got in [
            read_container(&Source::from_bytes("a.png", png.clone()), FormatId::Png),
            read_from_file("a.png", &png, FormatId::Png),
        ] {
            assert_eq!(
                got.text,
                vec![
                    TextEntry::new("Before", "one", TextOrigin::PngText),
                    TextEntry::new("After", "two", TextOrigin::PngText),
                ]
            );
            assert!(got.exif.as_deref().is_some_and(|e| e.starts_with(b"II*\0")));
            assert_eq!(got.hdr, Some(HdrKind::Pq));
        }
    }

    #[test]
    fn webp_odd_chunk_padding_exif_and_lossless_are_streamed() {
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &[0u8; 10]));
        body.extend(riff_chunk(b"VP8 ", &vec![7u8; 256 * 1024]));
        // odd-sized XMP followed by EXIF: the padding byte must be skipped exactly
        body.extend(riff_chunk(b"XMP ", b"<x>odd</x>"));
        body.extend(riff_chunk(b"EXIF", b"Exif\0\0II*\0rest"));
        body.extend(riff_chunk(b"ALPH", &[1, 2, 3]));
        let webp = riff_webp(body);
        for got in [
            read_container(&Source::from_bytes("a.webp", webp.clone()), FormatId::Webp),
            read_from_file("a.webp", &webp, FormatId::Webp),
        ] {
            assert_eq!(got.xmp.as_deref(), Some("<x>odd</x>"));
            assert!(got.exif.as_deref().is_some_and(|e| e.starts_with(b"II*\0")));
            assert!(got.lossless, "ALPH makes alpha lossless");
            assert!(got.text.is_empty());
        }
    }

    #[test]
    fn malformed_lengths_and_truncated_segments_are_bounded_and_keep_partial_data() {
        // PNG: a chunk claiming 4 GiB stops immediately without reading/allocating it.
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&u32::MAX.to_be_bytes());
        png.extend_from_slice(b"tEXt");
        png.extend_from_slice(b"A\0x");
        assert_eq!(read_container(&Source::from_bytes("huge.png", png), FormatId::Png), Container::default());

        // PNG: zero-length unknown chunks still advance, reaching later metadata.
        let mut png = PNG_SIGNATURE.to_vec();
        for _ in 0..1000 {
            png.extend(png_chunk(b"junk", b""));
        }
        png.extend(png_chunk(b"tEXt", b"After\0ok"));
        png.extend(png_chunk(b"IEND", b""));
        let got = read_container(&Source::from_bytes("zeros.png", png), FormatId::Png);
        assert_eq!(got.text, vec![TextEntry::new("After", "ok", TextOrigin::PngText)]);

        // JPEG: length 0, a huge length past the end, and a cut-off COM after a good one.
        let bad_len =
            read_container(&Source::from_bytes("bad.jpg", vec![0xff, 0xd8, 0xff, 0xe1, 0, 0]), FormatId::Jpeg);
        assert_eq!(bad_len, Container::default());
        let mut huge = vec![0xff, 0xd8, 0xff, 0xe1, 0xff, 0xff];
        huge.extend_from_slice(b"Exif\0\0x");
        assert_eq!(read_container(&Source::from_bytes("huge.jpg", huge), FormatId::Jpeg), Container::default());
        let mut jpeg = vec![0xff, 0xd8];
        for marker in [0xff, 0x01, 0xff, 0xd0] {
            jpeg.push(marker);
        }
        let comment = [b"one".as_slice()];
        jpeg.extend_from_slice(&[0xff, 0xfe]);
        jpeg.extend_from_slice(&((comment[0].len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(comment[0]);
        jpeg.extend_from_slice(&[0xff, 0xfe, 0x00, 0x20, b't', b'w', b'o']);
        let got = read_container(&Source::from_bytes("cut.jpg", jpeg), FormatId::Jpeg);
        assert_eq!(got.text, vec![TextEntry::new("Comment", "one", TextOrigin::JpegComment)]);

        // WebP: a chunk claiming 4 GiB stops, while zero-length chunks advance to XMP.
        let mut body = b"WEBP".to_vec();
        body.extend_from_slice(b"VP8 ");
        body.extend_from_slice(&u32::MAX.to_le_bytes());
        body.extend_from_slice(b"junk");
        let huge = riff_webp(body);
        assert_eq!(read_container(&Source::from_bytes("huge.webp", huge), FormatId::Webp), Container::default());
        let mut body = b"WEBP".to_vec();
        for _ in 0..1000 {
            body.extend(riff_chunk(b"junk", b""));
        }
        body.extend(riff_chunk(b"XMP ", b"<x>ok</x>"));
        let got = read_container(&Source::from_bytes("zeros.webp", riff_webp(body)), FormatId::Webp);
        assert_eq!(got.xmp.as_deref(), Some("<x>ok</x>"));
    }

    #[test]
    fn metadata_chunks_over_the_size_cap_are_skipped_and_later_chunks_are_still_read() {
        // WebP XMP over MAX_CHUNK (and odd, so a padding byte follows): skipped without allocating
        // the chunk body, then the following EXIF is read.
        let big = vec![b'x'; MAX_CHUNK + 1];
        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8X", &[0u8; 10]));
        body.extend(riff_chunk(b"XMP ", &big));
        body.extend(riff_chunk(b"EXIF", b"II*\0ok"));
        let got = read_container(&Source::from_bytes("cap.webp", riff_webp(body)), FormatId::Webp);
        assert!(got.xmp.is_none(), "over MAX_CHUNK is not read");
        assert_eq!(got.exif.as_deref(), Some(&b"II*\0ok"[..]));

        // PNG zTXt over MAX_CHUNK: skipped too, following tEXt is read.
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(png_chunk(b"zTXt", &big));
        png.extend(png_chunk(b"tEXt", b"After\0cap"));
        let got = read_container(&Source::from_bytes("cap.png", png), FormatId::Png);
        assert_eq!(got.text, vec![TextEntry::new("After", "cap", TextOrigin::PngText)]);
    }

    #[test]
    fn every_prefix_of_small_containers_reads_without_panicking_and_keeps_entries_in_order() {
        let expected_png =
            [TextEntry::new("A", "one", TextOrigin::PngText), TextEntry::new("B", "two", TextOrigin::PngText)];
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(png_chunk(b"tEXt", b"A\0one"));
        png.extend(png_chunk(b"IDAT", &vec![3u8; 4096]));
        png.extend(png_chunk(b"tEXt", b"B\0two"));
        png.extend(png_chunk(b"IEND", b""));
        for end in 0..=png.len() {
            let got = read_container(&Source::from_bytes("cut.png", png[..end].to_vec()), FormatId::Png);
            assert!(got.text.len() <= expected_png.len());
            assert_eq!(&got.text[..], &expected_png[..got.text.len()], "png cut at {end}");
        }

        let expected_jpeg = [
            TextEntry::new("Comment", "one", TextOrigin::JpegComment),
            TextEntry::new("Comment", "two", TextOrigin::JpegComment),
        ];
        let mut jpeg = vec![0xff, 0xd8];
        for (marker, payload) in [(0xfe, b"one".as_slice()), (0xfe, b"two".as_slice())] {
            jpeg.extend_from_slice(&[0xff, marker]);
            jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            jpeg.extend_from_slice(payload);
        }
        jpeg.extend_from_slice(&[0xff, 0xda, 0x00, 0x04, 0, 0]);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        for end in 0..=jpeg.len() {
            let got = read_container(&Source::from_bytes("cut.jpg", jpeg[..end].to_vec()), FormatId::Jpeg);
            assert!(got.text.len() <= expected_jpeg.len());
            assert_eq!(&got.text[..], &expected_jpeg[..got.text.len()], "jpeg cut at {end}");
        }

        let mut body = b"WEBP".to_vec();
        body.extend(riff_chunk(b"VP8 ", &vec![9u8; 4096]));
        body.extend(riff_chunk(b"XMP ", b"<x>streamed</x>"));
        body.extend(riff_chunk(b"EXIF", b"II*\0exif"));
        let webp = riff_webp(body);
        for end in 0..=webp.len() {
            let got = read_container(&Source::from_bytes("cut.webp", webp[..end].to_vec()), FormatId::Webp);
            assert!(got.xmp.is_none() || got.xmp.as_deref() == Some("<x>streamed</x>"), "webp cut at {end}");
            assert!(got.exif.is_none() || got.exif.as_deref() == Some(&b"II*\0exif"[..]), "webp cut at {end}");
        }
    }
}
