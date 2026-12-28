//! What AI image generators record about a picture, read into one structure per generator:
//!
//! - **NovelAI** (first class, following NAIS3's reader): PNG text chunks (`Comment` JSON with
//!   `Description`, `Software`, `Source`, `Title`), NAIS3's own `nais3-params` / `nais2-params`
//!   (prompt parts), the same JSON in EXIF `UserComment` / `ImageDescription` or XMP (WebP,
//!   JPEG), and "stealth" metadata hidden in the lowest bit of each pixel's alpha
//!   (`stealth_pngcomp`, gzip; `stealth_pnginfo`, plain) or of its red, green and blue
//!   (`stealth_rgbcomp`, `stealth_rgbinfo`).
//! - **Stable Diffusion WebUI** (A1111, Forge): the `parameters` text — prompt, `Negative
//!   prompt:` and the `Steps: …, Sampler: …` line.
//! - **ComfyUI**: the `prompt` (API graph) and `workflow` JSON, with the sampler's settings and
//!   the prompts it was wired to.

use std::borrow::Cow;

use iv_core::{FormatId, ImageBuf, ImageInfo, PixelFormat};

use crate::inflate::gunzip;
use crate::json::Json;
use crate::metadata::{TextEntry, TextOrigin};

/// Largest stealth payload read (NovelAI's are a few kilobytes).
pub const MAX_STEALTH: usize = 8 << 20;
/// Most bytes a compressed stealth payload inflates to.
const MAX_STEALTH_INFLATED: usize = 16 << 20;

/// Where the AI metadata was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MetaSource {
    /// PNG text chunks.
    PngChunks,
    /// EXIF text fields or the XMP packet (WebP, JPEG).
    WebpExifXmp,
    /// The lowest bit of each pixel's alpha.
    StealthAlpha,
    /// The lowest bits of each pixel's red, green and blue.
    StealthRgb,
}

impl MetaSource {
    pub fn name(self) -> &'static str {
        match self {
            MetaSource::PngChunks => "PNG text chunks",
            MetaSource::WebpExifXmp => "EXIF / XMP",
            MetaSource::StealthAlpha => "Stealth alpha LSB",
            MetaSource::StealthRgb => "Stealth RGB LSB",
        }
    }
}

/// NAIS3's split of the prompt: the fixed part, the variable (wildcard) part and the detail.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PromptParts {
    pub base: String,
    pub additional: String,
    pub detail: String,
}

/// One character of a NovelAI V4 / V4.5 multi-character prompt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CharacterPrompt {
    pub prompt: String,
    pub negative_prompt: String,
    /// Where the character stands (0..1 across and down), when positions are used.
    pub center: Option<(f64, f64)>,
}

/// One vibe transfer reference.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VibeEntry {
    pub strength: Option<f64>,
    pub info_extracted: Option<f64>,
}

/// NovelAI's generation settings (NAIS3's `ImageMetadata`).
#[derive(Clone, Debug, PartialEq)]
pub struct NovelAiMeta {
    pub source_kind: MetaSource,
    pub prompt: String,
    pub prompt_parts: Option<PromptParts>,
    pub negative_prompt: String,
    pub character_prompts: Vec<CharacterPrompt>,
    pub model: Option<String>,
    pub software: Option<String>,
    pub seed: Option<u64>,
    pub steps: Option<u32>,
    pub cfg_scale: Option<f64>,
    pub cfg_rescale: Option<f64>,
    pub sampler: Option<String>,
    pub noise_schedule: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Variety+ (`skip_cfg_above_sigma` set).
    pub variety: bool,
    pub smea: Option<bool>,
    pub smea_dyn: Option<bool>,
    pub use_coords: bool,
    pub quality_toggle: Option<bool>,
    /// 0 Heavy, 1 Light, 2 Furry focus, 3 Human focus, 4 None.
    pub uc_preset: Option<u32>,
    pub transparent_bg: Option<bool>,
    pub vibes: Vec<VibeEntry>,
    /// The generation JSON, pretty-printed.
    pub raw_json: Option<String>,
}

/// Stable Diffusion WebUI's `parameters`.
#[derive(Clone, Debug, PartialEq)]
pub struct WebUiMeta {
    pub source_kind: MetaSource,
    pub prompt: String,
    pub negative_prompt: String,
    /// The `Key: value` pairs of the settings line, in order.
    pub params: Vec<(String, String)>,
    pub raw: String,
}

impl WebUiMeta {
    /// The value of setting `key` (case-insensitive).
    pub fn param(&self, key: &str) -> Option<&str> {
        self.params.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    pub fn seed(&self) -> Option<u64> {
        self.param("Seed")?.trim().parse().ok()
    }
}

/// ComfyUI's graphs and what its sampler was given.
#[derive(Clone, Debug, PartialEq)]
pub struct ComfyUiMeta {
    pub source_kind: MetaSource,
    /// The API graph (`prompt`), pretty-printed.
    pub prompt_json: Option<String>,
    /// The editor graph (`workflow`), pretty-printed.
    pub workflow_json: Option<String>,
    pub prompt: String,
    pub negative_prompt: String,
    /// The sampler's and the model loader's settings.
    pub params: Vec<(String, String)>,
}

impl ComfyUiMeta {
    pub fn seed(&self) -> Option<u64> {
        self.params.iter().find(|(k, _)| k == "seed").and_then(|(_, v)| v.parse().ok())
    }
}

/// What one AI generator recorded.
#[derive(Clone, Debug, PartialEq)]
pub enum AiMeta {
    NovelAi(Box<NovelAiMeta>),
    WebUi(WebUiMeta),
    ComfyUi(ComfyUiMeta),
}

impl AiMeta {
    pub fn source_kind(&self) -> MetaSource {
        match self {
            AiMeta::NovelAi(m) => m.source_kind,
            AiMeta::WebUi(m) => m.source_kind,
            AiMeta::ComfyUi(m) => m.source_kind,
        }
    }

    /// The generator's name.
    pub fn generator(&self) -> &'static str {
        match self {
            AiMeta::NovelAi(_) => "NovelAI",
            AiMeta::WebUi(_) => "Stable Diffusion WebUI",
            AiMeta::ComfyUi(_) => "ComfyUI",
        }
    }

    pub fn prompt(&self) -> &str {
        match self {
            AiMeta::NovelAi(m) => &m.prompt,
            AiMeta::WebUi(m) => &m.prompt,
            AiMeta::ComfyUi(m) => &m.prompt,
        }
    }

    pub fn negative_prompt(&self) -> &str {
        match self {
            AiMeta::NovelAi(m) => &m.negative_prompt,
            AiMeta::WebUi(m) => &m.negative_prompt,
            AiMeta::ComfyUi(m) => &m.negative_prompt,
        }
    }

    pub fn seed(&self) -> Option<u64> {
        match self {
            AiMeta::NovelAi(m) => m.seed,
            AiMeta::WebUi(m) => m.seed(),
            AiMeta::ComfyUi(m) => m.seed(),
        }
    }
}

// ---- finding it ----

fn entry<'a>(entries: &'a [TextEntry], key: &str) -> Option<&'a TextEntry> {
    entries.iter().find(|e| e.key.eq_ignore_ascii_case(key))
}

/// The AI metadata in a container's text entries (PNG chunks, EXIF text fields) and XMP:
/// NovelAI first, then WebUI and ComfyUI. `None` when nothing there is from a known generator.
pub fn from_container(entries: &[TextEntry], xmp: Option<&str>) -> Option<AiMeta> {
    let nais =
        ["nais3-params", "nais2-params"].iter().find_map(|k| entry(entries, k)).and_then(|e| nais_params(&e.value));
    // NovelAI's own PNG chunks
    if let Some(comment) = entry(entries, "Comment").filter(|e| e.origin != TextOrigin::Exif)
        && let Some(json) = Json::parse(comment.value.trim()).filter(is_novelai_comment)
    {
        let outer = |k: &str| entry(entries, k).map(|e| e.value.as_str());
        let fields = Outer { description: outer("Description"), software: outer("Software"), source: outer("Source") };
        let kind = match comment.origin {
            TextOrigin::PngText | TextOrigin::PngZtxt | TextOrigin::PngItxt => MetaSource::PngChunks,
            _ => MetaSource::WebpExifXmp,
        };
        return Some(AiMeta::NovelAi(Box::new(novelai(&json, &fields, nais.as_ref(), kind))));
    }
    // the same JSON in EXIF's text fields or XMP (WebP, JPEG), alone or wrapped with its chunks
    let blobs = entries
        .iter()
        .filter(|e| e.origin == TextOrigin::Exif)
        .map(|e| e.value.clone())
        .chain(xmp.into_iter().flat_map(xmp_json_candidates));
    for blob in blobs {
        if let Some(meta) = novelai_from_blob(&blob, nais.as_ref(), MetaSource::WebpExifXmp) {
            return Some(AiMeta::NovelAi(Box::new(meta)));
        }
    }
    // NAIS3's parameters alone (an image NAIS3 saved without NovelAI's chunks)
    if let Some(nais) = &nais
        && let Some(meta) = novelai_from_json(nais, &Outer::default(), Some(nais), MetaSource::PngChunks)
    {
        return Some(AiMeta::NovelAi(Box::new(meta)));
    }
    // WebUI: `parameters` (PNG), or the same text in EXIF UserComment (JPEG, WebP)
    let webui_source = entry(entries, "parameters").map(|e| (e, MetaSource::PngChunks)).or_else(|| {
        entries
            .iter()
            .find(|e| e.origin == TextOrigin::Exif && looks_like_webui(&e.value))
            .map(|e| (e, MetaSource::WebpExifXmp))
    });
    if let Some((e, kind)) = webui_source
        && let Some(meta) = parse_webui(&e.value, kind)
    {
        return Some(AiMeta::WebUi(meta));
    }
    // ComfyUI
    let prompt = entry(entries, "prompt").and_then(|e| Json::parse(e.value.trim()));
    let workflow = entry(entries, "workflow").and_then(|e| Json::parse(e.value.trim()));
    if prompt.as_ref().is_some_and(is_comfy_graph) || workflow.as_ref().is_some_and(|w| w.get("nodes").is_some()) {
        return Some(AiMeta::ComfyUi(comfyui(prompt.as_ref(), workflow.as_ref(), MetaSource::PngChunks)));
    }
    None
}

/// Whether the pixels could hold stealth metadata worth looking for: a PNG, or a lossless WebP
/// (lossy compression destroys the lowest bits).
pub fn stealth_possible(info: &ImageInfo, webp_lossless: bool) -> bool {
    match info.format {
        FormatId::Png => true,
        FormatId::Webp => webp_lossless,
        _ => false,
    }
}

/// What a stealth payload said, by the generator that wrote it.
pub fn from_stealth(payload: &StealthPayload) -> Option<AiMeta> {
    let kind = if payload.rgb { MetaSource::StealthRgb } else { MetaSource::StealthAlpha };
    if let Some(meta) = novelai_from_blob(&payload.text, None, kind) {
        return Some(AiMeta::NovelAi(Box::new(meta)));
    }
    // the WebUI extension stores `parameters` text
    parse_webui(&payload.text, kind).map(AiMeta::WebUi)
}

/// JSON objects in an XMP packet: the packet itself is XML, so look for `{…}` spans (with XML
/// entities undone).
fn xmp_json_candidates(xmp: &str) -> Vec<String> {
    let unescaped = unescape_xmp(xmp);
    let unescaped: &str = &unescaped;
    let mut out = Vec::new();
    let b = unescaped.as_bytes();
    let mut i = 0;
    while let Some(start) = b[i..].iter().position(|&c| c == b'{').map(|p| p + i) {
        // the matching close brace, outside strings
        let (mut depth, mut in_str, mut esc, mut end) = (0i32, false, false, None);
        for (j, &c) in b.iter().enumerate().skip(start) {
            if in_str {
                match c {
                    _ if esc => esc = false,
                    b'\\' => esc = true,
                    b'"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { break };
        out.push(unescaped[start..=end].to_string());
        i = end + 1;
    }
    out
}

/// Undoes the XML entities XMP escapes JSON with in one pass (no copy at all when there are
/// none). The entities are those the old six sequential `replace`s handled; none of the
/// replacements produces a `&` that could feed another entity, so one left-to-right pass gives
/// the same string (and `&amp;quot;` still becomes `&quot;`, not `"`).
fn unescape_xmp(xmp: &str) -> Cow<'_, str> {
    if !xmp.as_bytes().contains(&b'&') {
        return Cow::Borrowed(xmp);
    }
    let bytes = xmp.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &bytes[i..];
            let entity = if rest.starts_with(b"&quot;") {
                Some(("\"", 6))
            } else if rest.starts_with(b"&apos;") {
                Some(("'", 6))
            } else if rest.starts_with(b"&lt;") {
                Some(("<", 4))
            } else if rest.starts_with(b"&gt;") {
                Some((">", 4))
            } else if rest.starts_with(b"&#10;") {
                Some(("\n", 5))
            } else if rest.starts_with(b"&amp;") {
                Some(("&", 5))
            } else {
                None
            };
            if let Some((replacement, len)) = entity {
                out.push_str(&xmp[copied..i]);
                out.push_str(replacement);
                i += len;
                copied = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&xmp[copied..]);
    Cow::Owned(out)
}

// ---- NovelAI ----

/// The text chunks around NovelAI's `Comment`.
#[derive(Default)]
struct Outer<'a> {
    description: Option<&'a str>,
    software: Option<&'a str>,
    source: Option<&'a str>,
}

fn is_novelai_comment(json: &Json) -> bool {
    json.as_object().is_some() && (json.get("prompt").is_some() || json.get("v4_prompt").is_some())
}

/// NovelAI JSON in one blob: the `Comment` itself (`{"prompt": …}`) or the chunks wrapped
/// together (`{"Description": …, "Comment": "{…}"}`, as stealth and some WebP writers store it).
fn novelai_from_blob(blob: &str, nais: Option<&Json>, kind: MetaSource) -> Option<NovelAiMeta> {
    let json = Json::parse(blob.trim())?;
    novelai_from_json(&json, &Outer::default(), nais, kind)
}

fn novelai_from_json(json: &Json, outer: &Outer<'_>, nais: Option<&Json>, kind: MetaSource) -> Option<NovelAiMeta> {
    if let Some(inner) = json.get("Comment") {
        // the comment is usually JSON in a string, sometimes an object
        let parsed;
        let comment = match inner {
            Json::String(s) => {
                parsed = Json::parse(s.trim())?;
                &parsed
            }
            other => other,
        };
        if !is_novelai_comment(comment) {
            return None;
        }
        let text = |k: &str| json.get(k).and_then(Json::as_str);
        let fields = Outer {
            description: text("Description").or(outer.description),
            software: text("Software").or(outer.software),
            source: text("Source").or(outer.source),
        };
        return Some(novelai(comment, &fields, nais, kind));
    }
    if is_novelai_comment(json) || json_find(json, "promptParts", 0).is_some() {
        return Some(novelai(json, outer, nais, kind));
    }
    None
}

/// The first member `key` anywhere in `json` (depth-limited).
fn json_find<'a>(json: &'a Json, key: &str, depth: usize) -> Option<&'a Json> {
    if depth > 8 {
        return None;
    }
    match json {
        Json::Object(m) => m
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .or_else(|| m.iter().find_map(|(_, v)| json_find(v, key, depth + 1))),
        Json::Array(a) => a.iter().find_map(|v| json_find(v, key, depth + 1)),
        _ => None,
    }
}

/// NAIS3's `nais3-params` / `nais2-params`: JSON, or base64 of JSON.
fn nais_params(value: &str) -> Option<Json> {
    let v = value.trim();
    Json::parse(v).or_else(|| {
        let bytes = base64_decode(v)?;
        let text = String::from_utf8(bytes).ok()?;
        Json::parse(text.trim())
    })
}

/// Standard or URL-safe base64, padding optional, whitespace ignored.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        acc = acc << 6 | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn prompt_parts(nais: &Json) -> Option<PromptParts> {
    let parts = json_find(nais, "promptParts", 0)?;
    let text =
        |keys: &[&str]| keys.iter().find_map(|k| parts.get(k).and_then(Json::as_str)).unwrap_or_default().to_string();
    let p = PromptParts {
        base: text(&["base", "fixed"]),
        additional: text(&["additional", "variable", "wildcard"]),
        detail: text(&["detail", "details"]),
    };
    (!(p.base.is_empty() && p.additional.is_empty() && p.detail.is_empty())).then_some(p)
}

fn novelai(c: &Json, outer: &Outer<'_>, nais: Option<&Json>, kind: MetaSource) -> NovelAiMeta {
    let s = |k: &str| c.get(k).and_then(Json::as_str).map(str::to_string);
    let f = |k: &str| c.get(k).and_then(Json::as_f64);
    let u = |k: &str| c.get(k).and_then(Json::as_u64);
    let b = |k: &str| c.get(k).and_then(Json::as_bool);
    // settings only NAIS3 records come from its parameters
    let nais_value = |k: &str| nais.and_then(|n| json_find(n, k, 0));
    let caption = |root: &str| c.path(&[root, "caption"]);
    let base_caption = |root: &str| caption(root).and_then(|cap| cap.get("base_caption")).and_then(Json::as_str);
    let chars = |root: &str| {
        caption(root).and_then(|cap| cap.get("char_captions")).and_then(Json::as_array).unwrap_or_default().to_vec()
    };
    let prompt = s("prompt")
        .filter(|p| !p.is_empty())
        .or_else(|| base_caption("v4_prompt").map(str::to_string))
        .or_else(|| outer.description.map(str::to_string))
        .unwrap_or_default();
    let negative_prompt = s("uc")
        .or_else(|| s("negative_prompt"))
        .filter(|p| !p.is_empty())
        .or_else(|| base_caption("v4_negative_prompt").map(str::to_string))
        .unwrap_or_default();
    let positives = chars("v4_prompt");
    let negatives = chars("v4_negative_prompt");
    let character_prompts = (0..positives.len().max(negatives.len()))
        .map(|i| {
            let text = |list: &[Json]| {
                list.get(i).and_then(|c| c.get("char_caption")).and_then(Json::as_str).unwrap_or_default().to_string()
            };
            let center = positives.get(i).and_then(|c| c.get("centers")).and_then(Json::as_array).and_then(|centers| {
                let first = centers.first()?;
                Some((first.get("x")?.as_f64()?, first.get("y")?.as_f64()?))
            });
            CharacterPrompt { prompt: text(&positives), negative_prompt: text(&negatives), center }
        })
        .filter(|c| !(c.prompt.is_empty() && c.negative_prompt.is_empty()))
        .collect();
    let list = |k: &str| c.get(k).and_then(Json::as_array).unwrap_or_default();
    let strengths = list("reference_strength_multiple");
    let extracted = list("reference_information_extracted_multiple");
    let images = list("reference_image_multiple");
    let vibe_count = strengths.len().max(extracted.len()).max(images.len());
    let vibes = (0..vibe_count)
        .map(|i| VibeEntry {
            strength: strengths.get(i).and_then(Json::as_f64),
            info_extracted: extracted.get(i).and_then(Json::as_f64),
        })
        .collect();
    let model = outer
        .source
        .map(str::to_string)
        .or_else(|| s("model"))
        .or_else(|| s("source"))
        .or_else(|| nais_value("model").and_then(Json::as_str).map(str::to_string));
    let quality_toggle = b("qualityToggle")
        .or_else(|| nais_value("qualityToggle").and_then(Json::as_bool))
        .or_else(|| Some(infer_quality_toggle(&prompt)));
    let uc_preset = u("ucPreset")
        .or_else(|| nais_value("ucPreset").and_then(Json::as_u64))
        .and_then(|v| u32::try_from(v).ok())
        .or_else(|| infer_uc_preset(&negative_prompt));
    NovelAiMeta {
        source_kind: kind,
        prompt,
        prompt_parts: nais.and_then(prompt_parts),
        negative_prompt,
        character_prompts,
        model,
        software: outer.software.map(str::to_string),
        seed: u("seed"),
        steps: u("steps").and_then(|v| u32::try_from(v).ok()),
        cfg_scale: f("scale"),
        cfg_rescale: f("cfg_rescale"),
        sampler: s("sampler"),
        noise_schedule: s("noise_schedule"),
        width: u("width").and_then(|v| u32::try_from(v).ok()),
        height: u("height").and_then(|v| u32::try_from(v).ok()),
        variety: c.get("skip_cfg_above_sigma").is_some_and(|v| !v.is_null()),
        smea: b("sm"),
        smea_dyn: b("sm_dyn"),
        use_coords: c
            .path(&["v4_prompt", "use_coords"])
            .and_then(Json::as_bool)
            .or_else(|| b("use_coords"))
            .unwrap_or(false),
        quality_toggle,
        uc_preset,
        transparent_bg: b("straight_alpha"),
        vibes,
        raw_json: Some(c.pretty()),
    }
}

const NAI_QUALITY_SUFFIXES: &[&str] =
    &[", very aesthetic, masterpiece, no text", ", very aesthetic, amazing quality, no text"];

const NAI_UC_HEAVY_V45: &str = "nsfw, lowres, artistic error, film grain, scan artifacts, worst quality, bad quality, jpeg artifacts, very displeasing, chromatic aberration, dithering, halftone, screentone, multiple views, logo, too many watermarks, negative space, blank page";
const NAI_UC_HEAVY_V5: &str = "lowres, artistic error, film grain, scan artifacts, worst quality, bad quality, jpeg artifacts, very displeasing, chromatic aberration, dithering, halftone, screentone, multiple views, logo, too many watermarks, negative space, blank page";
const NAI_UC_LIGHT_V45: &str = "nsfw, lowres, artistic error, scan artifacts, worst quality, bad quality, jpeg artifacts, multiple views, very displeasing, too many watermarks, negative space, blank page";
const NAI_UC_LIGHT_V5: &str = "lowres, bad hands, bad anatomy, artistic error, sepia, white haze, worst quality, very displeasing, jpeg artifacts, 0::ai-generated::";
const NAI_UC_HUMAN_V45: &str = "nsfw, lowres, artistic error, film grain, scan artifacts, worst quality, bad quality, jpeg artifacts, very displeasing, chromatic aberration, dithering, halftone, screentone, multiple views, logo, too many watermarks, negative space, blank page, @_@, mismatched pupils, glowing eyes, bad anatomy";
const NAI_UC_HUMAN_V5: &str = "lowres, artistic error, film grain, scan artifacts, worst quality, bad quality, jpeg artifacts, very displeasing, chromatic aberration, dithering, halftone, screentone, multiple views, logo, too many watermarks, negative space, blank page, @_@, mismatched pupils, glowing eyes, bad anatomy";

/// Infers whether NovelAI's quality tags suffix was appended when `qualityToggle` is omitted.
fn infer_quality_toggle(prompt: &str) -> bool {
    let trimmed = prompt.trim_end();
    NAI_QUALITY_SUFFIXES.iter().any(|suffix| trimmed.ends_with(suffix))
}

/// Infers NovelAI's UC preset index (`0` Heavy, `1` Light, `3` Human Focus) from the longest
/// matching preset prefix in the negative prompt, mirroring NAIS3's `inferUcPreset`.
fn infer_uc_preset(uc: &str) -> Option<u32> {
    let uc = uc.trim();
    let candidates: &[(u32, &str)] = &[
        (3, NAI_UC_HUMAN_V45),
        (3, NAI_UC_HUMAN_V5),
        (0, NAI_UC_HEAVY_V45),
        (0, NAI_UC_HEAVY_V5),
        (1, NAI_UC_LIGHT_V45),
        (1, NAI_UC_LIGHT_V5),
    ];
    candidates
        .iter()
        .filter(|(_, preset)| uc == *preset || uc.starts_with(preset) && uc[preset.len()..].starts_with(", "))
        .max_by_key(|(_, preset)| preset.len())
        .map(|(id, _)| *id)
}

// ---- Stable Diffusion WebUI ----

fn looks_like_webui(text: &str) -> bool {
    text.lines().any(|l| l.trim_start().starts_with("Steps: "))
}

/// A1111 / Forge `parameters`: the prompt, then `Negative prompt: …` (perhaps over several
/// lines), then the settings line starting `Steps: `. `None` without a settings line.
pub fn parse_webui(text: &str, kind: MetaSource) -> Option<WebUiMeta> {
    let lines: Vec<&str> = text.lines().collect();
    let settings_at = lines.iter().rposition(|l| l.trim_start().starts_with("Steps: "))?;
    let params = parse_webui_params(lines[settings_at]);
    let body = &lines[..settings_at];
    let negative_at = body.iter().position(|l| l.trim_start().starts_with("Negative prompt:"));
    let (prompt, negative) = match negative_at {
        Some(i) => {
            let mut neg = body[i..].join("\n");
            neg = neg.trim_start().trim_start_matches("Negative prompt:").trim().to_string();
            (body[..i].join("\n"), neg)
        }
        None => (body.join("\n"), String::new()),
    };
    // anything after the settings line (extensions' extra lines) stays in the raw text only
    Some(WebUiMeta {
        source_kind: kind,
        prompt: prompt.trim().to_string(),
        negative_prompt: negative,
        params,
        raw: text.to_string(),
    })
}

/// `Steps: 20, Sampler: Euler a, Lora hashes: "a: 1, b: 2", Seed: 1` as pairs; a quoted value
/// keeps its commas.
fn parse_webui_params(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        let Some(colon) = rest.find(':') else { break };
        let key = rest[..colon].trim().to_string();
        let mut value_part = rest[colon + 1..].trim_start();
        let value;
        if let Some(quoted) = value_part.strip_prefix('"') {
            let mut end = None;
            let mut esc = false;
            for (i, c) in quoted.char_indices() {
                match c {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => {
                        end = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            let end = end.unwrap_or(quoted.len());
            value = quoted[..end].replace("\\\"", "\"");
            value_part = quoted.get(end + 1..).unwrap_or("");
            rest = value_part.trim_start().strip_prefix(',').unwrap_or(value_part).trim_start();
        } else {
            let end = value_part.find(", ").or_else(|| value_part.find(',')).unwrap_or(value_part.len());
            value = value_part[..end].trim().to_string();
            rest = value_part[end..].trim_start_matches(',').trim_start();
        }
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

// ---- ComfyUI ----

fn is_comfy_graph(json: &Json) -> bool {
    json.as_object().is_some_and(|m| !m.is_empty() && m.iter().any(|(_, n)| n.get("class_type").is_some()))
}

fn comfyui(prompt: Option<&Json>, workflow: Option<&Json>, kind: MetaSource) -> ComfyUiMeta {
    let mut meta = ComfyUiMeta {
        source_kind: kind,
        prompt_json: prompt.map(Json::pretty),
        workflow_json: workflow.map(Json::pretty),
        prompt: String::new(),
        negative_prompt: String::new(),
        params: Vec::new(),
    };
    let Some(graph) = prompt.and_then(Json::as_object) else { return meta };
    let node = |id: &str| graph.iter().find(|(k, _)| k == id).map(|(_, v)| v);
    // the text a sampler input is wired to, through at most a few pass-through nodes
    let text_of = |link: Option<&Json>| -> String {
        let mut cur = link;
        for _ in 0..8 {
            let Some(id) = cur.and_then(Json::as_array).and_then(|l| l.first()) else { break };
            let found;
            if let Some(id) = id.as_str() {
                found = node(id);
            } else if let Some(id) = id.as_u64() {
                let mut buf = [0u8; 24];
                let mut at = buf.len();
                let mut v = id;
                if v == 0 {
                    at -= 1;
                    buf[at] = b'0';
                } else {
                    while v > 0 {
                        at -= 1;
                        buf[at] = b'0' + (v % 10) as u8;
                        v /= 10;
                    }
                }
                let key = std::str::from_utf8(&buf[at..]).unwrap_or_default();
                found = node(key);
            } else {
                break;
            }
            let Some(n) = found else { break };
            let inputs = n.get("inputs");
            if let Some(t) = inputs.and_then(|i| i.get("text").or_else(|| i.get("text_g"))).and_then(Json::as_str) {
                return t.to_string();
            }
            cur = inputs.and_then(|i| i.get("conditioning").or_else(|| i.get("conditioning_1")));
        }
        String::new()
    };
    fn class(n: &Json) -> &str {
        n.get("class_type").and_then(Json::as_str).unwrap_or_default()
    }
    let sampler = graph.iter().map(|(_, n)| n).find(|n| {
        let c = class(n);
        c.contains("KSampler") || c.contains("Sampler")
    });
    if let Some(s) = sampler
        && let Some(inputs) = s.get("inputs")
    {
        meta.prompt = text_of(inputs.get("positive"));
        meta.negative_prompt = text_of(inputs.get("negative"));
        for key in ["seed", "noise_seed", "steps", "cfg", "sampler_name", "scheduler", "denoise"] {
            if let Some(v) = inputs.get(key) {
                let text = match v {
                    Json::Number(n) => n.clone(),
                    Json::String(s) => s.clone(),
                    Json::Bool(b) => b.to_string(),
                    _ => continue,
                };
                let key = if key == "noise_seed" { "seed" } else { key };
                meta.params.push((key.to_string(), text));
            }
        }
    }
    for (_, n) in graph {
        let inputs = n.get("inputs");
        if let Some(ckpt) =
            inputs.and_then(|i| i.get("ckpt_name").or_else(|| i.get("unet_name"))).and_then(Json::as_str)
        {
            meta.params.push(("model".into(), ckpt.to_string()));
        }
        if class(n).contains("EmptyLatentImage")
            && let (Some(w), Some(h)) = (
                inputs.and_then(|i| i.get("width")).and_then(Json::as_u64),
                inputs.and_then(|i| i.get("height")).and_then(Json::as_u64),
            )
        {
            meta.params.push(("size".into(), format!("{w}x{h}")));
        }
    }
    if meta.prompt.is_empty() {
        // no sampler found: the first prompt node's text
        meta.prompt = graph
            .iter()
            .find_map(|(_, n)| n.get("inputs").and_then(|i| i.get("text")).and_then(Json::as_str))
            .unwrap_or_default()
            .to_string();
    }
    meta
}

// ---- stealth ----

/// A payload hidden in the pixels' lowest bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StealthPayload {
    /// The signature it starts with (`stealth_pngcomp` …).
    pub magic: &'static str,
    /// In red, green and blue (else in alpha).
    pub rgb: bool,
    pub compressed: bool,
    pub text: String,
}

/// The lowest bits of the stored pixels, in the order the writers put them: column by column
/// (x outer, y inner), one bit a pixel from alpha or three (red, green, blue).
struct LsbBits<'a> {
    data: &'a [u8],
    height: usize,
    format: PixelFormat,
    rgb: bool,
    /// Next bit, counted from the start.
    at: usize,
    total: usize,
    /// Column-major cursor: current pixel (x, y), its byte offset and the next channel.
    x: usize,
    y: usize,
    off: usize,
    stride: usize,
    bpp: usize,
    ch: usize,
}

impl<'a> LsbBits<'a> {
    fn new(data: &'a [u8], width: usize, height: usize, format: PixelFormat, rgb: bool) -> Self {
        let bpp = match format {
            PixelFormat::Rgba8 => 4,
            PixelFormat::Rgba16 => 8,
            PixelFormat::RgbaF32 => 0,
        };
        Self {
            data,
            height,
            format,
            rgb,
            at: 0,
            total: width * height * if rgb { 3 } else { 1 },
            x: 0,
            y: 0,
            off: 0,
            stride: width * bpp,
            bpp,
            ch: if rgb { 0 } else { 3 },
        }
    }

    fn total(&self) -> usize {
        self.total
    }

    #[inline]
    fn advance_pixel(&mut self) {
        self.y += 1;
        if self.y == self.height {
            self.y = 0;
            self.x += 1;
            self.off = self.x * self.bpp;
        } else {
            self.off += self.stride;
        }
    }

    fn bit_slow(&mut self) -> Option<u8> {
        if self.at >= self.total {
            return None;
        }
        self.at += 1;
        let byte = match self.format {
            PixelFormat::Rgba8 => *self.data.get(self.off + self.ch)?,
            // as an 8-bit reader of the 16-bit image sees it
            PixelFormat::Rgba16 => {
                let at = self.off + self.ch * 2;
                let v = u16::from_ne_bytes([*self.data.get(at)?, *self.data.get(at + 1)?]);
                (v >> 8) as u8
            }
            PixelFormat::RgbaF32 => return None,
        };
        let out = byte & 1;
        if self.rgb {
            self.ch += 1;
            if self.ch == 3 {
                self.ch = 0;
                self.advance_pixel();
            }
        } else {
            self.advance_pixel();
        }
        Some(out)
    }

    fn byte_slow(&mut self) -> Option<u8> {
        let mut acc = 0u8;
        for _ in 0..8 {
            acc = acc << 1 | self.bit_slow()?;
        }
        Some(acc)
    }

    /// Eight alpha bits of an RGBA8 image: eight pixels down one column.
    fn byte_alpha8(&mut self) -> Option<u8> {
        if self.at > self.total || self.total - self.at < 8 {
            return None;
        }
        self.at += 8;
        let data = self.data;
        let s = self.stride;
        if self.y + 8 < self.height {
            let base = self.off + 3;
            let last = base + 7 * s;
            if last >= data.len() {
                return None;
            }
            // SAFETY: `last < data.len()` and every address lies in `base..=last`.
            let b = |k: usize| unsafe { *data.get_unchecked(base + k * s) } & 1;
            let acc = b(0) << 7 | b(1) << 6 | b(2) << 5 | b(3) << 4 | b(4) << 3 | b(5) << 2 | b(6) << 1 | b(7);
            self.off += 8 * s;
            self.y += 8;
            return Some(acc);
        }
        let mut acc = 0u8;
        for _ in 0..8 {
            let at = self.off + 3;
            if at >= data.len() {
                return None;
            }
            // SAFETY: bounds checked just above.
            acc = acc << 1 | (unsafe { *data.get_unchecked(at) } & 1);
            self.advance_pixel();
        }
        Some(acc)
    }

    /// Eight RGB bits of an RGBA8 image (three bits per pixel, column-major).
    fn byte_rgb8(&mut self) -> Option<u8> {
        if self.at > self.total || self.total - self.at < 8 {
            return None;
        }
        self.at += 8;
        let data = self.data;
        let s = self.stride;
        if self.y + 4 <= self.height {
            let last = self.off + 3 * s + 2;
            if last >= data.len() {
                return None;
            }
            let mut off = self.off;
            let mut ch = self.ch;
            let mut acc = 0u8;
            for _ in 0..8 {
                // SAFETY: `off + ch` never passes `self.off + 3 * s + 2`, checked above.
                acc = acc << 1 | (unsafe { *data.get_unchecked(off + ch) } & 1);
                ch += 1;
                if ch == 3 {
                    ch = 0;
                    off += s;
                }
            }
            let advanced = (self.ch + 8) / 3;
            self.y += advanced;
            self.off = off;
            self.ch = ch;
            return Some(acc);
        }
        let mut acc = 0u8;
        for _ in 0..8 {
            let at = self.off + self.ch;
            if at >= data.len() {
                return None;
            }
            // SAFETY: bounds checked just above.
            acc = acc << 1 | (unsafe { *data.get_unchecked(at) } & 1);
            self.ch += 1;
            if self.ch == 3 {
                self.ch = 0;
                self.advance_pixel();
            }
        }
        Some(acc)
    }

    fn byte(&mut self) -> Option<u8> {
        match (self.format, self.rgb) {
            (PixelFormat::Rgba8, false) => self.byte_alpha8(),
            (PixelFormat::Rgba8, true) => self.byte_rgb8(),
            _ => self.byte_slow(),
        }
    }

    fn bytes(&mut self, n: usize) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.byte()?);
        }
        Some(out)
    }
}

const ALPHA_MAGICS: [(&str, bool); 2] = [("stealth_pngcomp", true), ("stealth_pnginfo", false)];
const RGB_MAGICS: [(&str, bool); 2] = [("stealth_rgbcomp", true), ("stealth_rgbinfo", false)];

/// The stealth payload in `img` (stored pixels), alpha first, then RGB. Reads only as many
/// pixels as the payload needs; `None` when there is none or it is damaged.
pub fn read_stealth(img: &ImageBuf) -> Option<StealthPayload> {
    if img.format() == PixelFormat::RgbaF32 {
        return None;
    }
    [false, true].into_iter().find_map(|rgb| read_stealth_in(img, rgb))
}

fn read_stealth_in(img: &ImageBuf, rgb: bool) -> Option<StealthPayload> {
    let mut bits = LsbBits::new(img.data(), img.width() as usize, img.height() as usize, img.format(), rgb);
    let magics = if rgb { RGB_MAGICS } else { ALPHA_MAGICS };
    let head = bits.bytes(magics[0].0.len())?;
    let &(magic, compressed) = magics.iter().find(|(m, _)| m.as_bytes() == head)?;
    let len_bits = u32::from_be_bytes(bits.bytes(4)?.try_into().ok()?) as usize;
    let len = len_bits.div_ceil(8);
    if len == 0 || len > MAX_STEALTH || bits.at + len * 8 > bits.total() {
        return None;
    }
    let payload = bits.bytes(len)?;
    let raw = if compressed { gunzip(&payload, MAX_STEALTH_INFLATED).ok()? } else { payload };
    let text = String::from_utf8_lossy(&raw).trim_end_matches('\0').to_string();
    Some(StealthPayload { magic, rgb, compressed, text })
}

/// `payload` hidden in a copy of `img` (Rgba8), the way the writers do it: what the tests and
/// `iv` use to make stealth images. `None` when the image is too small to hold it.
pub fn embed_stealth(img: &ImageBuf, magic: &str, payload: &[u8], rgb: bool) -> Option<ImageBuf> {
    if img.format() != PixelFormat::Rgba8 {
        return None;
    }
    let (w, h) = (img.width() as usize, img.height() as usize);
    let mut message = magic.as_bytes().to_vec();
    message.extend_from_slice(&((payload.len() * 8) as u32).to_be_bytes());
    message.extend_from_slice(payload);
    let per_pixel = if rgb { 3 } else { 1 };
    if message.len() * 8 > w * h * per_pixel {
        return None;
    }
    let mut data = img.data().to_vec();
    for (i, bit) in message.iter().flat_map(|b| (0..8).rev().map(move |k| (b >> k) & 1)).enumerate() {
        let (pixel, channel) = if rgb { (i / 3, i % 3) } else { (i, 3) };
        let (x, y) = (pixel / h, pixel % h);
        let at = (y * w + x) * 4 + channel;
        data[at] = (data[at] & !1) | bit;
    }
    ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba8, data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opaque(w: u32, h: u32) -> ImageBuf {
        ImageBuf::new(w, h, PixelFormat::Rgba8, vec![200; (w * h * 4) as usize]).unwrap()
    }

    #[test]
    fn stealth_round_trips_in_alpha_and_rgb_and_refuses_damage() {
        let json = r#"{"Description":"1girl","Software":"NovelAI","Source":"NovelAI Diffusion V4.5","Comment":"{\"prompt\":\"1girl, solo\",\"uc\":\"bad\",\"seed\":42,\"steps\":28}"}"#;
        let img = opaque(64, 48);
        for (magic, rgb, data) in [
            ("stealth_pnginfo", false, json.as_bytes().to_vec()),
            ("stealth_pngcomp", false, crate::inflate::gzip_stored(json.as_bytes())),
            ("stealth_rgbinfo", true, json.as_bytes().to_vec()),
            ("stealth_rgbcomp", true, crate::inflate::gzip_stored(json.as_bytes())),
        ] {
            let marked = embed_stealth(&img, magic, &data, rgb).unwrap();
            let payload = read_stealth(&marked).unwrap();
            assert_eq!(payload.magic, magic);
            assert_eq!(payload.rgb, rgb);
            assert_eq!(payload.text, json);
            let Some(AiMeta::NovelAi(m)) = from_stealth(&payload) else { panic!("{magic}: not NovelAI") };
            assert_eq!(m.prompt, "1girl, solo");
            assert_eq!(m.negative_prompt, "bad");
            assert_eq!(m.seed, Some(42));
            assert_eq!(m.model.as_deref(), Some("NovelAI Diffusion V4.5"));
            assert_eq!(m.software.as_deref(), Some("NovelAI"));
            assert_eq!(m.source_kind, if rgb { MetaSource::StealthRgb } else { MetaSource::StealthAlpha });
        }
        // nothing hidden, a cut-off payload, a payload claiming more than the image holds
        assert_eq!(read_stealth(&img), None);
        let short =
            embed_stealth(&img, "stealth_pngcomp", &crate::inflate::gzip_stored(json.as_bytes())[..40], false).unwrap();
        assert_eq!(read_stealth(&short), None, "a cut-off gzip stream");
        let mut lying = embed_stealth(&img, "stealth_pnginfo", b"{}", false).unwrap();
        let mut bad = lying.data().to_vec();
        // the length's top bit (bit 120 of the message) set: 2 GiB claimed
        let (x, y) = (120 / 48, 120 % 48);
        bad[(y * 64 + x) * 4 + 3] |= 1;
        lying = ImageBuf::new(64, 48, PixelFormat::Rgba8, bad).unwrap();
        assert_eq!(read_stealth(&lying), None);
        assert!(embed_stealth(&opaque(4, 4), "stealth_pnginfo", json.as_bytes(), false).is_none());
    }

    #[test]
    fn webui_parameters_split_into_prompt_negative_and_settings() {
        let text = "masterpiece, 1girl,\nblue hair\nNegative prompt: lowres,\nbad hands\n\
                    Steps: 20, Sampler: DPM++ 2M, Schedule type: Karras, CFG scale: 7, Seed: 3456789012, \
                    Size: 512x768, Model hash: abc123, Model: animefull, Lora hashes: \"x: 1a, y: 2b\", Version: v1.10";
        let m = parse_webui(text, MetaSource::PngChunks).unwrap();
        assert_eq!(m.prompt, "masterpiece, 1girl,\nblue hair");
        assert_eq!(m.negative_prompt, "lowres,\nbad hands");
        assert_eq!(m.param("steps"), Some("20"));
        assert_eq!(m.param("Sampler"), Some("DPM++ 2M"));
        assert_eq!(m.param("CFG scale"), Some("7"));
        assert_eq!(m.param("Lora hashes"), Some("x: 1a, y: 2b"));
        assert_eq!(m.param("Version"), Some("v1.10"));
        assert_eq!(m.seed(), Some(3_456_789_012));
        assert_eq!(parse_webui("just a caption", MetaSource::PngChunks), None);
        let no_negative = parse_webui("a cat\nSteps: 4, Seed: 1", MetaSource::PngChunks).unwrap();
        assert_eq!((no_negative.prompt.as_str(), no_negative.negative_prompt.as_str()), ("a cat", ""));
    }

    #[test]
    fn comfyui_graph_gives_the_sampler_settings_and_its_prompts() {
        let prompt = r#"{"3":{"class_type":"KSampler","inputs":{"seed":156680208700286,"steps":20,"cfg":8,
            "sampler_name":"euler","scheduler":"normal","denoise":1,"model":["4",0],"positive":["6",0],
            "negative":["7",0],"latent_image":["5",0]}},
            "4":{"class_type":"CheckpointLoaderSimple","inputs":{"ckpt_name":"v1-5.safetensors"}},
            "5":{"class_type":"EmptyLatentImage","inputs":{"width":512,"height":512,"batch_size":1}},
            "6":{"class_type":"CLIPTextEncode","inputs":{"text":"beautiful scenery","clip":["4",1]}},
            "7":{"class_type":"CLIPTextEncode","inputs":{"text":"text, watermark","clip":["4",1]}}}"#;
        let entries = vec![
            TextEntry::new("prompt", prompt, TextOrigin::PngText),
            TextEntry::new("workflow", r#"{"nodes":[],"links":[]}"#, TextOrigin::PngText),
        ];
        let Some(AiMeta::ComfyUi(m)) = from_container(&entries, None) else { panic!("not ComfyUI") };
        assert_eq!(m.prompt, "beautiful scenery");
        assert_eq!(m.negative_prompt, "text, watermark");
        assert_eq!(m.seed(), Some(156_680_208_700_286));
        assert!(m.params.contains(&("model".into(), "v1-5.safetensors".into())));
        assert!(m.params.contains(&("size".into(), "512x512".into())));
        assert!(m.workflow_json.is_some() && m.prompt_json.is_some());
    }

    fn reference_lsb_bytes(data: &[u8], w: usize, h: usize, format: PixelFormat, rgb: bool) -> Vec<u8> {
        let total = w * h * if rgb { 3 } else { 1 };
        let mut out = Vec::new();
        let mut acc = 0u8;
        let mut n = 0u32;
        for at in 0..total {
            let (pixel, channel) = if rgb { (at / 3, at % 3) } else { (at, 3) };
            let (x, y) = (pixel / h, pixel % h);
            let index = y * w + x;
            let v = match format {
                PixelFormat::Rgba8 => data[index * 4 + channel],
                PixelFormat::Rgba16 => {
                    let p = index * 8 + channel * 2;
                    (u16::from_ne_bytes([data[p], data[p + 1]]) >> 8) as u8
                }
                PixelFormat::RgbaF32 => unreachable!(),
            };
            acc = acc << 1 | (v & 1);
            n += 1;
            if n == 8 {
                out.push(acc);
                acc = 0;
                n = 0;
            }
        }
        out
    }

    #[test]
    fn lsb_cursor_matches_the_bit_by_bit_reference_on_odd_shapes() {
        for (w, h) in [(1, 1), (1, 100), (100, 1), (13, 7), (37, 19), (17, 33), (32, 9), (9, 32), (64, 48)] {
            let count = w * h;
            let data8: Vec<u8> = (0..count * 4).map(|i| (i * 73 + i / 7 + 19) as u8).collect();
            let data16: Vec<u8> = (0..count * 8).map(|i| (i * 29 + i / 11 + 3) as u8).collect();
            for rgb in [false, true] {
                for (format, data) in [(PixelFormat::Rgba8, &data8), (PixelFormat::Rgba16, &data16)] {
                    let bytes = w * h * if rgb { 3 } else { 1 } / 8;
                    let mut bits = LsbBits::new(data, w, h, format, rgb);
                    let got = bits.bytes(bytes).unwrap();
                    let want = reference_lsb_bytes(data, w, h, format, rgb)[..bytes].to_vec();
                    assert_eq!(got, want, "{w}x{h} {format:?} rgb={rgb}");
                    assert_eq!(bits.at, bytes * 8);
                }
            }
        }
    }

    fn rgba8(w: u32, h: u32, seed: u8) -> ImageBuf {
        let data: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i * 37 + usize::from(seed) * 11) as u8).collect();
        ImageBuf::new(w, h, PixelFormat::Rgba8, data).unwrap()
    }

    fn to_rgba16(img: &ImageBuf) -> ImageBuf {
        let data: Vec<u8> = img
            .data()
            .iter()
            .flat_map(|&b| {
                // keep the high byte the 8-bit reader sees, put noise in the low byte
                let v = (u16::from(b) << 8) | u16::from(b & 0x55);
                v.to_ne_bytes()
            })
            .collect();
        ImageBuf::new(img.width(), img.height(), PixelFormat::Rgba16, data).unwrap()
    }

    #[test]
    fn stealth_round_trips_on_odd_dimensions_and_partial_boundaries() {
        let json = br#"{"prompt":"cat","seed":7}"#;
        let gz = crate::inflate::gzip_stored(json);
        for (w, h) in [(37, 19), (17, 33), (32, 9), (13, 8), (8, 13), (64, 48)] {
            let base = rgba8(w, h, 5);
            for rgb in [false, true] {
                let per_pixel = if rgb { 3 } else { 1 };
                let capacity_bits = w as usize * h as usize * per_pixel;
                let payloads: [(&str, &[u8]); 2] = [("stealth_pnginfo", json), ("stealth_pngcomp", &gz)];
                for (magic, payload) in payloads {
                    let magic = if rgb { magic.replace("png", "rgb") } else { magic.to_string() };
                    let Some(marked) = embed_stealth(&base, &magic, payload, rgb) else {
                        // too small for this payload: reading it must still reject cleanly
                        assert!(magic.len() * 8 > capacity_bits || payload.len() * 8 + 160 > capacity_bits);
                        assert_eq!(read_stealth(&base), None);
                        continue;
                    };
                    let got = read_stealth(&marked).unwrap_or_else(|| panic!("{w}x{h} {magic}"));
                    assert_eq!(got.magic, magic);
                    assert_eq!(got.rgb, rgb);
                    assert_eq!(got.text, std::str::from_utf8(json).unwrap());
                    // the 16-bit reader sees the same lowest bit of each channel
                    let wide = to_rgba16(&marked);
                    assert_eq!(read_stealth(&wide), Some(got), "{w}x{h} {magic} rgba16");
                }
            }
        }
        // tiny shapes that cannot hold even the signature
        for (w, h) in [(1, 1), (1, 100), (100, 1)] {
            let base = rgba8(w, h, 9);
            assert_eq!(read_stealth(&base), None, "{w}x{h}");
            assert!(embed_stealth(&base, "stealth_rgbinfo", json, true).is_none());
        }
        // RGB can fit a shorter payload on 100x1 (alpha cannot)
        let base = rgba8(100, 1, 9);
        let marked = embed_stealth(&base, "stealth_rgbinfo", b"{}", true).unwrap();
        let got = read_stealth(&marked).unwrap();
        assert_eq!((got.magic, got.rgb, got.text.as_str()), ("stealth_rgbinfo", true, "{}"));
        // exact capacity: message bits == total bits, and height is not a multiple of 8
        let base = rgba8(32, 9, 3);
        let exact = b"0123456789abcdefg"; // 15 + 4 + 17 = 36 bytes == 32 * 9 bits / 8
        assert_eq!(exact.len() + 19, 36);
        let marked = embed_stealth(&base, "stealth_pnginfo", exact, false).unwrap();
        assert_eq!(read_stealth(&marked).unwrap().text, "0123456789abcdefg");
        // a payload one byte past capacity is refused by the embedder
        assert!(embed_stealth(&base, "stealth_pnginfo", b"0123456789abcdefgh", false).is_none());
    }

    #[test]
    fn noisy_images_and_truncated_stealth_payloads_are_rejected() {
        let base = rgba8(256, 256, 1);
        assert_eq!(read_stealth(&base), None);
        let noisy: Vec<u8> = (0..256 * 256 * 4).map(|i| ((i * 181 + i / 13) & 0xff) as u8).collect();
        let noisy = ImageBuf::new(256, 256, PixelFormat::Rgba8, noisy).unwrap();
        assert_eq!(read_stealth(&noisy), None);
        // a payload whose length claims more than the image holds
        let base = rgba8(64, 48, 2);
        let json = br#"{"prompt":"x"}"#;
        let mut marked = embed_stealth(&base, "stealth_pnginfo", json, false).unwrap();
        let mut data = marked.data().to_vec();
        // the length's top bit (bit 16*8+... -> after magic 16 bytes, first length bit)
        let bit_at = 16 * 8;
        let pixel = bit_at;
        let (x, y) = (pixel / 48, pixel % 48);
        data[(y * 64 + x) * 4 + 3] ^= 1;
        marked = ImageBuf::new(64, 48, PixelFormat::Rgba8, data).unwrap();
        assert_eq!(read_stealth(&marked), None);
        // compressed stream cut off after the header
        let cut = embed_stealth(&base, "stealth_pngcomp", &crate::inflate::gzip_stored(json)[..20], false).unwrap();
        assert_eq!(read_stealth(&cut), None);
    }

    #[test]
    fn comfyui_handles_broken_cyclic_and_numeric_links() {
        let prompt = r#"{"1":{"class_type":"KSampler","inputs":{"seed":1,"positive":["2",0],"negative":["3",0]}},
            "2":{"class_type":"CLIPTextEncode","inputs":{"conditioning":["4",0]}},
            "3":{"class_type":"CLIPTextEncode","inputs":{"conditioning":["1",0]}},
            "4":{"class_type":"CLIPTextEncode","inputs":{"conditioning":["2",0]}}}"#;
        let entries = vec![TextEntry::new("prompt", prompt, TextOrigin::PngText)];
        let Some(AiMeta::ComfyUi(m)) = from_container(&entries, None) else { panic!("cyclic graph") };
        assert_eq!(m.prompt, "");
        assert_eq!(m.negative_prompt, "");
        assert_eq!(m.seed(), Some(1));
        // broken links and missing nodes: no panic, empty prompt
        let broken = r#"{"1":{"class_type":"KSampler","inputs":{"seed":"abc","positive":["999",0],
            "negative":[123,0],"steps":20}},"2":{"class_type":"CheckpointLoaderSimple","inputs":{"unet_name":"u.safetensors"}},
            "3":{"class_type":"EmptyLatentImage","inputs":{"width":640,"height":480}}}"#;
        let entries = vec![TextEntry::new("prompt", broken, TextOrigin::PngText)];
        let Some(AiMeta::ComfyUi(m)) = from_container(&entries, None) else { panic!("broken graph") };
        assert_eq!(m.prompt, "");
        assert_eq!(m.negative_prompt, "");
        assert_eq!(m.params.iter().filter(|(k, _)| k == "model").count(), 1);
        assert!(m.params.contains(&("size".into(), "640x480".into())));
        // numeric links resolve to string node ids, and conditioning pass-through follows
        let numeric = r#"{"1":{"class_type":"KSampler","inputs":{"noise_seed":42,"positive":[6,0],
            "negative":["7",0]}},"6":{"class_type":"CLIPTextEncode","inputs":{"text":"cat"}},
            "7":{"class_type":"CLIPTextEncode","inputs":{"conditioning":["8",0]}},
            "8":{"class_type":"CLIPTextEncode","inputs":{"text_g":"dog"}}}"#;
        let entries = vec![TextEntry::new("prompt", numeric, TextOrigin::PngText)];
        let Some(AiMeta::ComfyUi(m)) = from_container(&entries, None) else { panic!("numeric graph") };
        assert_eq!(m.prompt, "cat");
        assert_eq!(m.negative_prompt, "dog");
        assert_eq!(m.seed(), Some(42));
        // workflow-only and broken/empty graphs
        for (prompt, workflow) in
            [("not json", r#"{"nodes":[]}"#), ("{}", r#"{"nodes":[]}"#), (r#"{"1":{"inputs":{}}}"#, r#"{"nodes":[]}"#)]
        {
            let entries = vec![
                TextEntry::new("prompt", prompt, TextOrigin::PngText),
                TextEntry::new("workflow", workflow, TextOrigin::PngText),
            ];
            let Some(AiMeta::ComfyUi(m)) = from_container(&entries, None) else {
                panic!("workflow-only {prompt}");
            };
            assert_eq!(m.prompt, "");
            assert!(m.workflow_json.is_some());
        }
        // empty prompt with no workflow, or malformed workflow, is not ComfyUI
        assert!(from_container(&[TextEntry::new("prompt", "{}", TextOrigin::PngText)], None).is_none());
        let deep = format!("{}{}", "[".repeat(2000), "]".repeat(2000));
        let entries = vec![
            TextEntry::new("prompt", deep.clone(), TextOrigin::PngText),
            TextEntry::new("workflow", deep, TextOrigin::PngText),
        ];
        assert!(from_container(&entries, None).is_none());
    }

    #[test]
    fn base64_in_both_alphabets() {
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ").unwrap(), b"hello world");
        assert_eq!(base64_decode("-_8").unwrap(), [0xfb, 0xff]);
        assert_eq!(base64_decode("not base64!"), None);
    }

    #[test]
    fn json_inside_xmp_is_found() {
        let xmp = r#"<x:xmpmeta><rdf:Description exif:UserComment="{&quot;prompt&quot;:&quot;cat&quot;,&quot;seed&quot;:7}"/></x:xmpmeta>"#;
        let found = xmp_json_candidates(xmp);
        assert_eq!(found, vec![r#"{"prompt":"cat","seed":7}"#.to_string()]);
        let Some(AiMeta::NovelAi(m)) = from_container(&[], Some(xmp)) else { panic!("not found") };
        assert_eq!((m.prompt.as_str(), m.seed, m.source_kind), ("cat", Some(7), MetaSource::WebpExifXmp));
    }

    #[test]
    fn single_pass_xmp_unescape_matches_the_six_replaces_exactly() {
        let old = |s: &str| {
            s.replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&#10;", "\n")
                .replace("&amp;", "&")
        };
        let cases = [
            "plain text {\"a\":1}",
            "&quot;quoted&quot; &apos;x&apos;",
            "&lt;tag&gt; &#10; next",
            "&amp;quot; stays &quot; literally",
            "&amp;lt;&amp;gt;&amp;amp;",
            "&quot&amp;t; and &quo&amp;t;",
            "&&quot;&#10;&#10;&gt;&lt;&apos;&amp;",
            "no trailing entity &amp",
            "unicode 한국어 &lt;한글&gt; {\"seed\":&quot;7&quot;}",
            "&amp;#10; is not an entity after &amp;",
        ];
        for case in cases {
            let want = old(case);
            assert_eq!(unescape_xmp(case).as_ref(), want.as_str(), "{case}");
        }
        // and the found JSON candidates are unchanged for escaped packets
        let xmp = r#"<x:xmpmeta exif:UserComment="{&quot;prompt&quot;:&quot;a &amp; b&quot;,&quot;seed&quot;:7}"/></x:xmpmeta>"#;
        assert_eq!(xmp_json_candidates(xmp), vec![r#"{"prompt":"a & b","seed":7}"#.to_string()]);
    }
}
