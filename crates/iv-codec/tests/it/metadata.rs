//! The metadata reader on real files made at test time: NovelAI PNGs (text chunks, NAIS3's
//! parameters, stealth alpha LSB in PNG and lossless WebP), WebP with EXIF / XMP, WebUI
//! `parameters`, a JPEG with EXIF and an ICC profile, an Ultra HDR JPEG, and damaged metadata.

use iv_codec::ai_meta::{AiMeta, MetaSource, embed_stealth};
use iv_codec::inflate::crc32;
use iv_codec::metadata::{ExifField, HdrKind, TextOrigin, read_container};
use iv_codec::{Metadata, default_registry};
use iv_core::{CancelToken, FormatId, ImageBuf, PixelFormat, Source};
use png::text_metadata::ITXtChunk;

use crate::support::avif_props::{colr_icc, with_properties};
use crate::support::gain_map;

const W: u32 = 256;
const H: u32 = 160;

/// Mid-grey RGBA pixels with alpha 255 (NovelAI's are opaque, the stealth bits in alpha).
fn pixels() -> Vec<u8> {
    (0..W * H).flat_map(|i| [(i % 251) as u8, 128, (i % 7 * 30) as u8, 255]).collect()
}

/// An RGBA PNG of `rgba` with these tEXt chunks, then a zTXt and a compressed iTXt (each made
/// by the `png` crate's own zlib), before the image data.
fn png_with(rgba: &[u8], text: &[(&str, &str)], ztxt: &[(&str, &str)], itxt: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, W, H);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    for (k, v) in ztxt {
        enc.add_ztxt_chunk(k.to_string(), v.to_string()).unwrap();
    }
    let mut w = enc.write_header().unwrap();
    for (k, v) in text {
        // NovelAI writes UTF-8 into tEXt
        let data = [k.as_bytes(), b"\0", v.as_bytes()].concat();
        w.write_chunk(png::chunk::ChunkType(*b"tEXt"), &data).unwrap();
    }
    for (k, v) in itxt {
        let mut chunk = ITXtChunk::new(k.to_string(), v.to_string());
        chunk.compressed = true;
        chunk.compress_text().unwrap();
        w.write_text_chunk(&chunk).unwrap();
    }
    w.write_image_data(rgba).unwrap();
    w.finish().unwrap();
    out
}

fn meta(name: &str, bytes: Vec<u8>, pixels: Option<&ImageBuf>) -> Metadata {
    default_registry().metadata(&Source::from_bytes(name, bytes), pixels).unwrap()
}

fn novelai(m: &Metadata) -> &iv_codec::ai_meta::NovelAiMeta {
    match &m.ai {
        Some(AiMeta::NovelAi(n)) => n,
        other => panic!("expected NovelAI metadata, got {other:?}"),
    }
}

/// A NovelAI V4.5 generation: two characters with positions, two vibes, Variety+.
const COMMENT: &str = r#"{"prompt": "2girls, {masterpiece}, 한국어 prompt", "steps": 28, "height": 1216, "width": 832,
 "scale": 5.5, "uncond_scale": 0.0, "cfg_rescale": 0.2, "seed": 3141592653, "n_samples": 1,
 "noise_schedule": "karras", "sampler": "k_euler_ancestral", "sm": false, "sm_dyn": false,
 "skip_cfg_above_sigma": 58.0, "straight_alpha": false,
 "reference_information_extracted_multiple": [1.0, 0.5], "reference_strength_multiple": [0.6, 0.35],
 "uc": "lowres, bad anatomy", "request_type": "PromptGenerateRequest", "signed_hash": "abc=",
 "v4_prompt": {"caption": {"base_caption": "2girls, {masterpiece}",
   "char_captions": [{"char_caption": "girl, red hair", "centers": [{"x": 0.3, "y": 0.5}]},
                     {"char_caption": "girl, blue hair", "centers": [{"x": 0.7, "y": 0.5}]}]},
   "use_coords": true, "use_order": true},
 "v4_negative_prompt": {"caption": {"base_caption": "lowres, bad anatomy",
   "char_captions": [{"char_caption": "extra arms", "centers": [{"x": 0.3, "y": 0.5}]},
                     {"char_caption": "", "centers": [{"x": 0.7, "y": 0.5}]}]}, "legacy_uc": false}}"#;

/// NAIS3's own parameters, as it embeds them (base64 of JSON).
fn nais3_params() -> String {
    let json = r#"{"promptParts":{"base":"2girls, {masterpiece}","additional":"__outfits__","detail":"sunset, rim light"},"qualityToggle":true,"ucPreset":0}"#;
    base64(json.as_bytes())
}

fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    b.chunks(3)
        .flat_map(|c| {
            let n =
                u32::from(c[0]) << 16 | u32::from(*c.get(1).unwrap_or(&0)) << 8 | u32::from(*c.get(2).unwrap_or(&0));
            (0..4).map(move |i| if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' })
        })
        .collect()
}

#[test]
fn a_novelai_v45_png_is_read_from_its_text_chunks() {
    let png = png_with(
        &pixels(),
        &[
            ("Title", "NovelAI generated image"),
            ("Description", "2girls, {masterpiece}, 한국어 prompt"),
            ("Software", "NovelAI"),
            ("Source", "NovelAI Diffusion V4.5 4BDE2A90"),
            ("Generation time", "4.2"),
            ("Comment", COMMENT),
            ("nais3-params", &nais3_params()),
        ],
        &[("Author", "tester")],
        &[("Notes", "zlib-compressed iTXt, 한글")],
    );
    let m = meta("nai.png", png, None);
    assert_eq!(m.info.format, FormatId::Png);
    let n = novelai(&m);
    assert_eq!(n.source_kind, MetaSource::PngChunks);
    assert_eq!(n.prompt, "2girls, {masterpiece}, 한국어 prompt");
    assert_eq!(n.negative_prompt, "lowres, bad anatomy");
    assert_eq!(n.model.as_deref(), Some("NovelAI Diffusion V4.5 4BDE2A90"));
    assert_eq!(n.software.as_deref(), Some("NovelAI"));
    assert_eq!(n.seed, Some(3_141_592_653));
    assert_eq!(n.steps, Some(28));
    assert_eq!(n.cfg_scale, Some(5.5));
    assert_eq!(n.cfg_rescale, Some(0.2));
    assert_eq!(n.sampler.as_deref(), Some("k_euler_ancestral"));
    assert_eq!(n.noise_schedule.as_deref(), Some("karras"));
    assert_eq!((n.width, n.height), (Some(832), Some(1216)));
    assert!(n.variety, "skip_cfg_above_sigma is set");
    assert_eq!((n.smea, n.smea_dyn), (Some(false), Some(false)));
    assert!(n.use_coords);
    assert_eq!(n.transparent_bg, Some(false));
    // characters pair the positive and negative captions, with their positions
    assert_eq!(n.character_prompts.len(), 2);
    assert_eq!(n.character_prompts[0].prompt, "girl, red hair");
    assert_eq!(n.character_prompts[0].negative_prompt, "extra arms");
    assert_eq!(n.character_prompts[0].center, Some((0.3, 0.5)));
    assert_eq!(n.character_prompts[1].prompt, "girl, blue hair");
    assert_eq!(n.character_prompts[1].center, Some((0.7, 0.5)));
    // vibes
    assert_eq!(n.vibes.len(), 2);
    assert_eq!((n.vibes[0].strength, n.vibes[0].info_extracted), (Some(0.6), Some(1.0)));
    assert_eq!((n.vibes[1].strength, n.vibes[1].info_extracted), (Some(0.35), Some(0.5)));
    // NAIS3's prompt parts and the settings only it records
    let parts = n.prompt_parts.as_ref().expect("prompt parts");
    assert_eq!(parts.base, "2girls, {masterpiece}");
    assert_eq!(parts.additional, "__outfits__");
    assert_eq!(parts.detail, "sunset, rim light");
    assert_eq!(n.quality_toggle, Some(true));
    assert_eq!(n.uc_preset, Some(0));
    assert!(n.raw_json.as_deref().unwrap().contains("\n  \"seed\": 3141592653,"));
    // the compressed chunks were inflated, and every chunk is kept for the raw view
    let text = |k: &str| m.text.iter().find(|e| e.key == k).map(|e| (e.value.as_str(), e.origin));
    assert_eq!(text("Author"), Some(("tester", TextOrigin::PngZtxt)));
    assert_eq!(text("Notes"), Some(("zlib-compressed iTXt, 한글", TextOrigin::PngItxt)));
    assert_eq!(text("Title"), Some(("NovelAI generated image", TextOrigin::PngText)));
    assert_eq!(m.hdr, None);
}

/// gzip of `data` with real Huffman coding: the `png` crate's zlib stream from a zTXt chunk,
/// rewrapped.
fn gzip(data: &str) -> Vec<u8> {
    let png = png_with(&pixels(), &[], &[("k", data)], &[]);
    let at = png.windows(4).position(|w| w == b"zTXt").unwrap();
    let len = u32::from_be_bytes(png[at - 4..at].try_into().unwrap()) as usize;
    let zlib = &png[at + 4 + 3..at + 4 + len];
    let deflate = &zlib[2..zlib.len() - 4];
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    out.extend_from_slice(deflate);
    out.extend_from_slice(&crc32(data.as_bytes()).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// NovelAI's stealth payload: its chunks as one JSON object, the comment as a string in it.
fn stealth_json() -> String {
    let comment = COMMENT.replace('\n', " ");
    let quoted: String = comment.chars().flat_map(|c| if c == '"' { vec!['\\', '"'] } else { vec![c] }).collect();
    format!(
        r#"{{"Title": "NovelAI generated image", "Description": "2girls", "Software": "NovelAI", "Source": "NovelAI Diffusion V4.5 4BDE2A90", "Comment": "{quoted}"}}"#
    )
}

fn rgba(data: Vec<u8>) -> ImageBuf {
    ImageBuf::new(W, H, PixelFormat::Rgba8, data).unwrap()
}

#[test]
fn stealth_alpha_metadata_in_a_png_and_a_lossless_webp() {
    // ASCII only: the gzip helper goes through a Latin-1 zTXt chunk
    let json = stealth_json().replace("한국어 ", "");
    for (magic, payload) in [("stealth_pngcomp", gzip(&json)), ("stealth_pnginfo", json.as_bytes().to_vec())] {
        let marked = embed_stealth(&rgba(pixels()), magic, &payload, false).unwrap();
        let check = |m: &Metadata, what: &str| {
            let n = novelai(m);
            assert_eq!(n.source_kind, MetaSource::StealthAlpha, "{what}");
            assert_eq!(n.prompt, "2girls, {masterpiece}, prompt", "{what}");
            assert_eq!(n.seed, Some(3_141_592_653), "{what}");
            assert_eq!(n.character_prompts.len(), 2, "{what}");
            assert_eq!(n.model.as_deref(), Some("NovelAI Diffusion V4.5 4BDE2A90"), "{what}");
            let raw = m.text.iter().find(|e| e.origin == TextOrigin::Stealth).expect("payload kept");
            assert_eq!(raw.key, magic);
            assert_eq!(raw.value, json);
        };
        // a PNG without text chunks: decoded on demand, or read from pixels handed in
        let png = png_with(marked.data(), &[], &[], &[]);
        check(&meta("stealth.png", png.clone(), None), &format!("{magic} PNG, decoded here"));
        check(&meta("stealth.png", png, Some(&marked)), &format!("{magic} PNG, pixels handed in"));
        // a lossless WebP keeps the alpha bits
        let webp = webp::Encoder::from_rgba(marked.data(), W, H).encode_lossless().to_vec();
        let decoded =
            default_registry().decode_unmanaged(&Source::from_bytes("s.webp", webp.clone()), &CancelToken::never());
        assert_eq!(decoded.unwrap().image.data(), marked.data(), "lossless");
        check(&meta("stealth.webp", webp, None), &format!("{magic} lossless WebP"));
    }
}

#[test]
fn damaged_stealth_and_broken_json_fall_back_without_failing() {
    // a cut-off gzip payload
    let json = stealth_json().replace("한국어 ", "");
    let cut = gzip(&json)[..60].to_vec();
    let marked = embed_stealth(&rgba(pixels()), "stealth_pngcomp", &cut, false).unwrap();
    let m = meta("cut.png", png_with(marked.data(), &[], &[], &[]), None);
    assert!(m.ai.is_none());
    assert!(m.text.is_empty());
    // a stealth payload that is not JSON (nor WebUI parameters)
    let marked = embed_stealth(&rgba(pixels()), "stealth_pnginfo", b"{\"prompt\": broken", false).unwrap();
    let m = meta("junk.png", png_with(marked.data(), &[], &[], &[]), Some(&marked));
    assert!(m.ai.is_none());
    assert_eq!(m.text.len(), 1, "the payload is still shown raw");
    // a Comment chunk that is not JSON: the chunks are still listed
    let png = png_with(&pixels(), &[("Software", "NovelAI"), ("Comment", "{\"prompt\": \"a\", ")], &[], &[]);
    let m = meta("broken.png", png, None);
    assert!(m.ai.is_none());
    assert_eq!(m.text.len(), 2);
    // a PNG with no metadata at all
    let m = meta("plain.png", png_with(&pixels(), &[], &[], &[]), None);
    assert!(m.ai.is_none() && m.text.is_empty() && m.exif.is_empty() && m.xmp.is_none());
}

/// A little-endian TIFF block: IFD0 with ImageDescription and Software, and an EXIF IFD with
/// UserComment (`UNICODE` and UTF-16, as A1111 and NAIS write it).
fn exif_block(description: &str, user_comment: &str) -> Vec<u8> {
    let desc = [description.as_bytes(), b"\0"].concat();
    let software = b"NovelAI\0".to_vec();
    let mut comment = b"UNICODE\0".to_vec();
    comment.extend(user_comment.encode_utf16().flat_map(u16::to_be_bytes));
    // layout: header 8, IFD0 (3 entries) at 8, EXIF IFD (1 entry) after it, then the values
    let ifd0_len = 2 + 3 * 12 + 4;
    let exif_at = 8 + ifd0_len;
    let exif_len = 2 + 12 + 4;
    let desc_at = exif_at + exif_len;
    let software_at = desc_at + desc.len();
    let comment_at = software_at + software.len();
    let mut t = b"II*\0".to_vec();
    t.extend_from_slice(&8u32.to_le_bytes());
    let entry = |t: &mut Vec<u8>, tag: u16, kind: u16, count: usize, value: u32| {
        t.extend_from_slice(&tag.to_le_bytes());
        t.extend_from_slice(&kind.to_le_bytes());
        t.extend_from_slice(&(count as u32).to_le_bytes());
        t.extend_from_slice(&value.to_le_bytes());
    };
    t.extend_from_slice(&3u16.to_le_bytes());
    entry(&mut t, 0x010E, 2, desc.len(), desc_at as u32);
    entry(&mut t, 0x0131, 2, software.len(), software_at as u32);
    entry(&mut t, 0x8769, 4, 1, exif_at as u32);
    t.extend_from_slice(&0u32.to_le_bytes());
    t.extend_from_slice(&1u16.to_le_bytes());
    entry(&mut t, 0x9286, 7, comment.len(), comment_at as u32);
    t.extend_from_slice(&0u32.to_le_bytes());
    t.extend_from_slice(&desc);
    t.extend_from_slice(&software);
    t.extend_from_slice(&comment);
    t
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

/// A lossy WebP of the test pixels rewritten into the extended container with `extra` chunks.
fn webp_with(extra: &[Vec<u8>], flags: u8) -> Vec<u8> {
    let simple = webp::Encoder::from_rgba(&pixels(), W, H).encode(80.0).to_vec();
    // the image chunks, without a VP8X the encoder may have written
    let mut image = Vec::new();
    let mut flags = flags;
    let mut pos = 12;
    while pos + 8 <= simple.len() {
        let len = u32::from_le_bytes(simple[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let end = pos + 8 + len + (len & 1);
        match &simple[pos..pos + 4] {
            b"VP8X" => {}
            tag => {
                if tag == b"ALPH" {
                    flags |= 0x10;
                }
                image.extend_from_slice(&simple[pos..end.min(simple.len())]);
            }
        }
        pos = end;
    }
    let le24 = |v: u32| [v as u8, (v >> 8) as u8, (v >> 16) as u8];
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&le24(W - 1));
    vp8x.extend_from_slice(&le24(H - 1));
    let mut body = b"WEBP".to_vec();
    body.extend(riff_chunk(b"VP8X", &vp8x));
    body.extend_from_slice(&image);
    for c in extra {
        body.extend_from_slice(c);
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

#[test]
fn novelai_json_in_a_webps_exif_and_xmp() {
    let wrapped = stealth_json();
    let exif = exif_block("2girls", &wrapped);
    let m = meta("nai.webp", webp_with(&[riff_chunk(b"EXIF", &exif)], 0x08), None);
    let n = novelai(&m);
    assert_eq!(n.source_kind, MetaSource::WebpExifXmp);
    assert_eq!(n.prompt, "2girls, {masterpiece}, 한국어 prompt");
    assert_eq!(n.seed, Some(3_141_592_653));
    assert_eq!(n.software.as_deref(), Some("NovelAI"));
    assert!(m.exif.iter().any(|(f, v)| *f == ExifField::Software && v == "NovelAI"));
    assert!(m.text.iter().any(|e| e.key == "UserComment" && e.origin == TextOrigin::Exif));
    // in XMP instead, XML-escaped
    let escaped = COMMENT.replace('&', "&amp;").replace('"', "&quot;");
    let xmp = format!(r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:Description nai:Comment="{escaped}"/></x:xmpmeta>"#);
    let m = meta("nai-xmp.webp", webp_with(&[riff_chunk(b"XMP ", xmp.as_bytes())], 0x04), None);
    assert!(m.xmp.as_deref().unwrap().starts_with("<x:xmpmeta"));
    let n = novelai(&m);
    assert_eq!(n.source_kind, MetaSource::WebpExifXmp);
    assert_eq!(n.character_prompts.len(), 2);
    assert_eq!(n.negative_prompt, "lowres, bad anatomy");
}

#[test]
fn webui_parameters_in_a_png_and_a_jpegs_user_comment() {
    let params = "masterpiece, 1girl\nNegative prompt: lowres\nSteps: 30, Sampler: DPM++ 2M Karras, CFG scale: 6.5, \
                  Seed: 987654321, Size: 512x768, Model: anything-v5";
    let m = meta("a1111.png", png_with(&pixels(), &[("parameters", params)], &[], &[]), None);
    let Some(AiMeta::WebUi(w)) = &m.ai else { panic!("{:?}", m.ai) };
    assert_eq!(w.source_kind, MetaSource::PngChunks);
    assert_eq!(w.prompt, "masterpiece, 1girl");
    assert_eq!(w.negative_prompt, "lowres");
    assert_eq!(w.param("Steps"), Some("30"));
    assert_eq!(w.param("Sampler"), Some("DPM++ 2M Karras"));
    assert_eq!(w.param("CFG scale"), Some("6.5"));
    assert_eq!(w.seed(), Some(987_654_321));
    assert_eq!(m.ai.as_ref().unwrap().seed(), Some(987_654_321));
    // the WebUI saves JPEGs with the same text in EXIF UserComment
    let rgb: Vec<u8> = pixels().chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let jpeg = gain_map::jpeg(&rgb, W, H, false);
    let exif = [b"Exif\0\0".as_slice(), &exif_block("", params)].concat();
    let jpeg = gain_map::with_segments(&jpeg, &[gain_map::segment(0xe1, &exif)]);
    let m = meta("a1111.jpg", jpeg, None);
    let Some(AiMeta::WebUi(w)) = &m.ai else { panic!("{:?}", m.ai) };
    assert_eq!(w.source_kind, MetaSource::WebpExifXmp);
    assert_eq!(w.prompt, "masterpiece, 1girl");
}

#[test]
fn a_photos_exif_icc_comment_and_an_ultra_hdr_jpeg() {
    let rgb: Vec<u8> = pixels().chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let jpeg = gain_map::jpeg(&rgb, W, H, false);
    let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
    let icc_segment = [b"ICC_PROFILE\0\x01\x01".as_slice(), &icc].concat();
    let exif = [b"Exif\0\0".as_slice(), &exif_block("a lake at dawn", "")].concat();
    let file = gain_map::with_segments(
        &jpeg,
        &[
            gain_map::segment(0xe1, &exif),
            gain_map::segment(0xe2, &icc_segment),
            gain_map::segment(0xfe, b"shot on film"),
        ],
    );
    let m = meta("photo.jpg", file.clone(), None);
    assert_eq!(m.info.format, FormatId::Jpeg);
    assert_eq!(m.file_size, Some(file.len() as u64));
    assert!(m.ai.is_none());
    assert!(m.exif.iter().any(|(f, v)| *f == ExifField::Software && v == "NovelAI"));
    assert!(m.icc_description.as_deref().is_some_and(|d| !d.is_empty()), "{:?}", m.icc_description);
    assert!(
        m.text.iter().any(|e| e.key == "Comment" && e.value == "shot on film" && e.origin == TextOrigin::JpegComment)
    );
    assert!(m.text.iter().any(|e| e.key == "ImageDescription" && e.value == "a lake at dawn"));
    assert_eq!(m.hdr, None);
    // an Ultra HDR JPEG says so
    let map = gain_map::jpeg(&vec![128u8; (W / 2 * H / 2) as usize], W / 2, H / 2, true);
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);
    let m = meta("ultra.jpg", gain_map::ultra_hdr(&jpeg, &map, true), None);
    assert_eq!(m.hdr, Some(HdrKind::GainMap));
}

#[test]
fn a_pq_png_is_reported_as_hdr() {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, 2, 1);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Sixteen);
    let mut w = enc.write_header().unwrap();
    w.write_chunk(png::chunk::ChunkType(*b"cICP"), &[9, 16, 0, 1]).unwrap();
    w.write_image_data(&[0u8; 12]).unwrap();
    w.finish().unwrap();
    assert_eq!(meta("pq.png", out, None).hdr, Some(HdrKind::Pq));
}

#[test]
fn lossy_webp_with_lossless_alph_chunk_keeps_stealth_metadata() {
    // NovelAI / NAIS3 WebP converters store lossy VP8 colour + lossless ALPH chunk containing
    // stealth_pngcomp in the alpha LSBs. `read_container` must treat ALPH as stealth-capable.
    let json = stealth_json().replace("한국어 ", "");
    let img = ImageBuf::new(W, H, PixelFormat::Rgba8, pixels()).unwrap();
    let gz = gzip(&json);
    let marked = embed_stealth(&img, "stealth_pngcomp", &gz, false).unwrap();
    let lossy_bytes = webp::Encoder::from_rgba(marked.data(), W, H).encode(85.0).to_vec();
    // Verify the encoded file actually uses VP8 + ALPH (lossy colour, lossless alpha).
    assert!(lossy_bytes.windows(4).any(|w| w == b"ALPH"), "lossy RGBA webp carries ALPH chunk");
    assert!(lossy_bytes.windows(4).any(|w| w == b"VP8 "), "lossy RGBA webp uses VP8 frame");

    // Both decoded-from-file (None) and pre-decoded pixels (Some) must extract full NovelAI metadata.
    for pre in [None, Some(&marked)] {
        let m = meta("nai_lossy_alpha.webp", lossy_bytes.clone(), pre);
        let n = novelai(&m);
        assert_eq!(n.source_kind, MetaSource::StealthAlpha);
        assert_eq!(n.seed, Some(3_141_592_653));
        assert_eq!(n.steps, Some(28));
        assert_eq!(n.character_prompts.len(), 2);
    }
}

/// Rewrites the AVIF's single `colr` `nclx` code points in place (same box sizes, so the `iloc`
/// offsets stay right).
fn with_nclx(mut file: Vec<u8>, primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Vec<u8> {
    let at = file.windows(4).position(|w| w == b"nclx").expect("an nclx colr box");
    file[at + 4..at + 6].copy_from_slice(&primaries.to_be_bytes());
    file[at + 6..at + 8].copy_from_slice(&transfer.to_be_bytes());
    file[at + 8..at + 10].copy_from_slice(&matrix.to_be_bytes());
    file[at + 10] = if full_range { 0x80 } else { 0 };
    file
}

#[test]
fn avif_hdr_code_points_are_read_by_the_streaming_metadata_reader() {
    let testdata = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/avif");
    let base = std::fs::read(testdata.join("opaque.avif")).unwrap();
    let read =
        |bytes: Vec<u8>| iv_codec::metadata::read_container(&Source::from_bytes("h.avif", bytes), FormatId::Avif);
    assert_eq!(read(base.clone()).hdr, None, "the encoder's SDR AVIF");
    // Alpha-item AVIFs (and the BT.601 fixture) pass the same primary/alpha validation.
    for name in ["alpha.avif", "alpha10.avif", "bt601-patches.avif"] {
        assert_eq!(read(std::fs::read(testdata.join(name)).unwrap()).hdr, None, "{name}");
    }
    let sdr = with_nclx(base.clone(), 9, 13, 9, true);
    assert_eq!(read(sdr.clone()).hdr, None);
    let pq = with_nclx(base.clone(), 9, 16, 9, true);
    assert_eq!(read(pq.clone()).hdr, Some(HdrKind::Pq));
    let hlg = with_nclx(base.clone(), 9, 18, 9, false);
    assert_eq!(read(hlg).hdr, Some(HdrKind::Hlg));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hdr.avif");
    std::fs::write(&path, &pq).unwrap();
    assert_eq!(iv_codec::metadata::read_container(&Source::from_path(&path), FormatId::Avif).hdr, Some(HdrKind::Pq));

    // A PQ `nclx` wins with an ICC profile beside it (as libavif writes both); ICC + SDR stays SDR.
    let with_icc = with_properties(&pq, &[colr_icc(b"PROFILE")]);
    assert_eq!(read(with_icc).hdr, Some(HdrKind::Pq));
    let sdr_icc = with_properties(&sdr, &[colr_icc(b"PROFILE")]);
    assert_eq!(read(sdr_icc).hdr, None);

    // A 64-bit top-level box after mdat is skipped cleanly.
    let mut free = 1u32.to_be_bytes().to_vec();
    free.extend_from_slice(b"free");
    free.extend_from_slice(&(16u64 + 64).to_be_bytes());
    free.extend_from_slice(&[0u8; 64]);
    let mut with_free = pq.clone();
    with_free.extend_from_slice(&free);
    assert_eq!(read(with_free).hdr, Some(HdrKind::Pq));

    // Truncating anywhere (including inside meta or mdat) is rejected without panicking.
    for end in 0..pq.len() {
        assert_eq!(read(pq[..end].to_vec()).hdr, None, "cut at {end}");
    }
    // Huge 64-bit box lengths are rejected immediately.
    let mut huge = b"\0\0\0\x01free".to_vec();
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    huge.extend_from_slice(&[0u8; 32]);
    assert_eq!(read(huge).hdr, None);
    // A corrupt meta box (box size beyond the file) is rejected too.
    let mut corrupt = pq.clone();
    corrupt[36..40].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(read(corrupt).hdr, None);
    // A malformed ipco child box is rejected like avif-parse rejects it.
    let mut bad_props = pq.clone();
    let ipco_at = bad_props.windows(4).position(|w| w == b"ipco").unwrap();
    bad_props[ipco_at - 4..ipco_at].copy_from_slice(&7u32.to_be_bytes());
    assert_eq!(read(bad_props).hdr, None);
}

#[test]
fn ultra_hdr_gain_map_detection_covers_mpf_non_mpf_multi_entry_and_hdr_base() {
    let rgb: Vec<u8> = pixels().chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    let base = gain_map::jpeg(&rgb, W, H, false);
    let map_rgb = vec![128u8; (W / 2 * H / 2) as usize];
    let map = gain_map::jpeg(&map_rgb, W / 2, H / 2, true);
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);

    for with_mpf in [true, false] {
        let file = gain_map::ultra_hdr(&base, &map, with_mpf);
        let m = meta("ultra.jpg", file.clone(), None);
        assert_eq!(m.hdr, Some(HdrKind::GainMap), "with_mpf={with_mpf}");
        // File-backed source must take the same streaming path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ultra.jpg");
        std::fs::write(&path, &file).unwrap();
        let m = default_registry().metadata(&Source::from_path(&path), None).unwrap();
        assert_eq!(m.hdr, Some(HdrKind::GainMap), "file with_mpf={with_mpf}");
    }

    // MPF lists a plain preview JPEG first and the actual gain map second.
    let preview = gain_map::jpeg(&vec![100u8; (W / 2 * H / 2) as usize], W / 2, H / 2, true);
    let multi = gain_map::multi_picture(&base, &[&preview, &map], true, map.len());
    assert_eq!(meta("multi.jpg", multi, None).hdr, Some(HdrKind::GainMap));

    // A map whose base rendition is HDR is not reported as an HDR gain map.
    let hdr_map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, true)]);
    let file = gain_map::ultra_hdr(&base, &hdr_map, true);
    assert_eq!(meta("hdr-base.jpg", file, None).hdr, None);
}

/// A PNG chunk with its length, type, data and CRC.
fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut both = kind.to_vec();
    both.extend_from_slice(data);
    out.extend_from_slice(&crc32(&both).to_be_bytes());
    out
}

/// An RGB PNG whose image data is split into `part`-byte IDAT chunks, with a `tEXt` chunk before
/// the image data and another after it.
fn multi_idat_png(w: u32, h: u32, rgb: &[u8], part: usize) -> Vec<u8> {
    let mut base = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut base, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(rgb).unwrap();
        writer.finish().unwrap();
    }
    assert_eq!(&base[..8], b"\x89PNG\r\n\x1a\n");
    let mut out = base[..8].to_vec();
    let mut idat = Vec::new();
    let mut at = 8;
    while at + 12 <= base.len() {
        let len = u32::from_be_bytes(base[at..at + 4].try_into().unwrap()) as usize;
        let kind = &base[at + 4..at + 8];
        let body = &base[at + 8..at + 8 + len];
        match kind {
            b"IHDR" => {
                out.extend_from_slice(&base[at..at + 12 + len]);
                out.extend_from_slice(&png_chunk(b"tEXt", b"Before\0value before"));
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => {
                for piece in idat.chunks(part) {
                    out.extend_from_slice(&png_chunk(b"IDAT", piece));
                }
                out.extend_from_slice(&png_chunk(b"tEXt", b"After\0value after"));
                out.extend_from_slice(&base[at..at + 12]);
            }
            _ => out.extend_from_slice(&base[at..at + 12 + len]),
        }
        at += 12 + len;
    }
    out
}

/// The metadata signature of a source, for comparing file and memory reads.
fn meta_result(src: &Source) -> Result<String, String> {
    default_registry().metadata(src, None).map(|m| format!("{m:?}")).map_err(|e| e.to_string())
}

#[test]
fn png_metadata_is_identical_from_file_and_memory_before_and_after_idat() {
    let w = 48;
    let h = 32;
    let rgb: Vec<u8> = (0..w * h).flat_map(|i| [(i * 3) as u8, (i * 5) as u8, (i * 7) as u8]).collect();
    let png = multi_idat_png(w, h, &rgb, 96);

    let from_mem = meta_result(&Source::from_bytes("multi.png", png.clone())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.png");
    std::fs::write(&path, &png).unwrap();
    let from_file = meta_result(&Source::from_path(&path)).unwrap();
    assert_eq!(from_mem, from_file, "metadata from a file and from memory must match");

    let m = default_registry().metadata(&Source::from_bytes("multi.png", png.clone()), None).unwrap();
    let keys: Vec<&str> = m.text.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, ["Before", "After"]);
    assert_eq!(m.text[0].value, "value before");
    assert_eq!(m.text[1].value, "value after");

    // A large IDAT (well past the 64 KiB read buffer) is skipped whole: both text chunks survive.
    let mut big = png[..8].to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    big.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    big.extend_from_slice(&png_chunk(b"tEXt", b"Before\0value before"));
    big.extend_from_slice(&png_chunk(b"IDAT", &vec![0x5Au8; 130_000]));
    big.extend_from_slice(&png_chunk(b"tEXt", b"After\0value after"));
    big.extend_from_slice(&png_chunk(b"IEND", &[]));
    let mem = meta_result(&Source::from_bytes("big.png", big.clone())).unwrap();
    std::fs::write(&path, &big).unwrap();
    let file = meta_result(&Source::from_path(&path)).unwrap();
    assert_eq!(mem, file);
    let m = default_registry().metadata(&Source::from_bytes("big.png", big), None).unwrap();
    assert_eq!(m.text.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["Before", "After"]);
}

#[test]
fn every_truncated_prefix_of_a_multi_idat_png_gives_the_same_streamed_metadata() {
    let w = 40;
    let h = 24;
    let rgb: Vec<u8> = (0..w * h).flat_map(|i| [(i * 11) as u8, (i * 13) as u8, (i * 17) as u8]).collect();
    let png = multi_idat_png(w, h, &rgb, 64);
    let idat_at = png.windows(4).position(|win| win == b"IDAT").unwrap();
    let after_data_at = png.windows(17).position(|win| win == b"After\0value after").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.png");
    let mut saw_before_only = false;
    for cut in 0..=png.len() {
        let prefix = &png[..cut];
        std::fs::write(&path, prefix).unwrap();
        let from_file = read_container(&Source::from_path(&path), FormatId::Png);
        let from_memory = read_container(&Source::from_bytes("cut.png", prefix.to_vec()), FormatId::Png);
        assert_eq!(from_file, from_memory, "file and memory differ at cut {cut}");
        let meta_file = meta_result(&Source::from_path(&path));
        let meta_memory = meta_result(&Source::from_bytes("cut.png", prefix.to_vec()));
        assert_eq!(meta_file, meta_memory, "metadata from file and memory differ at cut {cut}");
        if cut > idat_at && cut < after_data_at {
            assert_eq!(from_memory.text.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["Before"], "cut {cut}");
            saw_before_only = true;
        }
    }
    let full = read_container(&Source::from_bytes("full.png", png.clone()), FormatId::Png);
    assert_eq!(full.text.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["Before", "After"]);
    assert!(saw_before_only, "a prefix before the after-IDAT text must show only the first chunk");
    assert_eq!(full.text.len(), 2);
}
