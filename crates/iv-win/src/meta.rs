//! What the image info window shows, as text: the AI generator's settings as name / value rows,
//! the prompts (NAIS3's prompt parts, the characters with their positions), the file and EXIF
//! report, and the raw text metadata. Platform independent and tested without a window; the
//! window (`win::meta_window`) only puts these strings into its controls.

use std::path::Path;

use iv_codec::Metadata;
use iv_codec::ai_meta::{AiMeta, MetaSource, NovelAiMeta};
use iv_codec::metadata::{ExifField, HdrKind, number};
use iv_core::Orientation;

use crate::i18n::{Strings, fill};

/// The name of the place the AI metadata came from.
pub fn source_name(kind: MetaSource, t: &Strings) -> &'static str {
    match kind {
        MetaSource::PngChunks => t.meta_src_png,
        MetaSource::WebpExifXmp => t.meta_src_exif,
        MetaSource::StealthAlpha => t.meta_src_alpha,
        MetaSource::StealthRgb => t.meta_src_rgb,
    }
}

/// `NovelAI · PNG text chunks`: the status line once the metadata is read.
pub fn summary(ai: &AiMeta, t: &Strings) -> String {
    fill(t.meta_found, &[("generator", ai.generator()), ("source", source_name(ai.source_kind(), t))])
}

fn on_off(v: bool, t: &Strings) -> &'static str {
    if v { t.meta_on } else { t.meta_off }
}

/// `5.5`, `0.35`: at most four decimals, no trailing zeros.
fn decimal(v: f64) -> String {
    number(v, 4)
}

fn uc_preset(v: u32, t: &Strings) -> String {
    match v {
        0 => t.meta_uc_heavy.to_string(),
        1 => t.meta_uc_light.to_string(),
        2 => t.meta_uc_furry.to_string(),
        3 => t.meta_uc_human.to_string(),
        4 => t.meta_uc_none.to_string(),
        other => other.to_string(),
    }
}

fn novelai_rows(m: &NovelAiMeta, t: &Strings) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut add = |name: &str, value: Option<String>| {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            rows.push((name.to_string(), v));
        }
    };
    add(t.meta_generator, Some(m.software.clone().unwrap_or_else(|| "NovelAI".into())));
    add(t.meta_model, m.model.clone());
    add(t.meta_seed, m.seed.map(|v| v.to_string()));
    add(t.meta_steps, m.steps.map(|v| v.to_string()));
    add(t.meta_cfg, m.cfg_scale.map(decimal));
    add(t.meta_cfg_rescale, m.cfg_rescale.map(decimal));
    add(t.meta_sampler, m.sampler.clone());
    add(t.meta_schedule, m.noise_schedule.clone());
    add(t.meta_resolution, m.width.zip(m.height).map(|(w, h)| format!("{w} × {h}")));
    add(t.meta_variety, Some(on_off(m.variety, t).to_string()));
    let smea = match (m.smea, m.smea_dyn) {
        (None, None) => None,
        (s, d) => Some(format!("{} / {}", on_off(s.unwrap_or(false), t), on_off(d.unwrap_or(false), t))),
    };
    add(t.meta_smea, smea);
    add(t.meta_uc_preset, m.uc_preset.map(|v| uc_preset(v, t)));
    add(t.meta_quality, m.quality_toggle.map(|v| on_off(v, t).to_string()));
    if !m.character_prompts.is_empty() || m.use_coords {
        add(t.meta_coords, Some(on_off(m.use_coords, t).to_string()));
    }
    add(t.meta_transparent, m.transparent_bg.filter(|v| *v).map(|v| on_off(v, t).to_string()));
    let vibes = (!m.vibes.is_empty()).then(|| {
        let opt = |v: Option<f64>| v.map_or_else(|| "–".to_string(), decimal);
        m.vibes
            .iter()
            .enumerate()
            .map(|(i, v)| {
                fill(
                    t.meta_vibe_entry,
                    &[("n", &(i + 1).to_string()), ("strength", &opt(v.strength)), ("info", &opt(v.info_extracted))],
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    });
    add(t.meta_vibes, vibes);
    add(t.meta_source, Some(source_name(m.source_kind, t).to_string()));
    rows
}

/// One stat card in the NAIS3-style left column grid. `wide` cards span both columns (long
/// strings like the model name or vibe transfer summary).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatCard {
    pub label: String,
    pub value: String,
    pub wide: bool,
}

/// The settings arranged as NAIS3-style stat cards: compact 2-column parameters first (Seed,
/// Steps, CFG, CFG Rescale, Sampler, Schedule, Resolution, Quality, UC Preset, Variety+ …), then
/// full-width cards (Model, Vibes, Source) at the bottom.
pub fn ai_cards(ai: &AiMeta, t: &Strings) -> Vec<StatCard> {
    match ai {
        AiMeta::NovelAi(m) => {
            let mut compact = Vec::new();
            let mut wide = Vec::new();
            let add = |target: &mut Vec<StatCard>, name: &str, value: Option<String>, is_wide: bool| {
                if let Some(v) = value.filter(|v| !v.is_empty()) {
                    target.push(StatCard { label: name.to_string(), value: v, wide: is_wide });
                }
            };
            add(&mut compact, t.meta_seed, m.seed.map(|v| v.to_string()), false);
            add(&mut compact, t.meta_steps, m.steps.map(|v| v.to_string()), false);
            add(&mut compact, t.meta_cfg, m.cfg_scale.map(decimal), false);
            add(&mut compact, t.meta_cfg_rescale, m.cfg_rescale.map(decimal), false);
            add(&mut compact, t.meta_sampler, m.sampler.clone(), false);
            add(&mut compact, t.meta_schedule, m.noise_schedule.clone(), false);
            add(&mut compact, t.meta_resolution, m.width.zip(m.height).map(|(w, h)| format!("{w} × {h}")), false);
            add(&mut compact, t.meta_quality, m.quality_toggle.map(|v| on_off(v, t).to_string()), false);
            add(&mut compact, t.meta_uc_preset, m.uc_preset.map(|v| uc_preset(v, t)), false);
            if m.variety {
                add(&mut compact, t.meta_variety, Some(on_off(true, t).to_string()), false);
            }
            if let (Some(s), Some(d)) = (m.smea, m.smea_dyn)
                && (s || d)
            {
                add(&mut compact, t.meta_smea, Some(format!("{} / {}", on_off(s, t), on_off(d, t))), false);
            }
            if m.transparent_bg == Some(true) {
                add(&mut compact, t.meta_transparent, Some(on_off(true, t).to_string()), false);
            }
            add(&mut wide, t.meta_model, m.model.clone(), true);
            if !m.vibes.is_empty() {
                let opt = |v: Option<f64>| v.map_or_else(|| "–".to_string(), decimal);
                let vibes = m
                    .vibes
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        fill(
                            t.meta_vibe_entry,
                            &[
                                ("n", &(i + 1).to_string()),
                                ("strength", &opt(v.strength)),
                                ("info", &opt(v.info_extracted)),
                            ],
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                add(&mut wide, t.meta_vibes, Some(vibes), true);
            }
            compact.extend(wide);
            compact
        }
        _ => ai_rows(ai, t)
            .into_iter()
            .map(|(label, value)| {
                let wide = value.len() > 24 || label == t.meta_model;
                StatCard { label, value, wide }
            })
            .collect(),
    }
}

/// The settings as name / value rows for the list on the left of the AI tab.
pub fn ai_rows(ai: &AiMeta, t: &Strings) -> Vec<(String, String)> {
    match ai {
        AiMeta::NovelAi(m) => novelai_rows(m, t),
        AiMeta::WebUi(m) => {
            let mut rows = vec![(t.meta_generator.to_string(), ai.generator().to_string())];
            rows.extend(m.params.iter().cloned());
            rows.push((t.meta_source.to_string(), source_name(m.source_kind, t).to_string()));
            rows
        }
        AiMeta::ComfyUi(m) => {
            let mut rows = vec![(t.meta_generator.to_string(), ai.generator().to_string())];
            for (k, v) in &m.params {
                let name = match k.as_str() {
                    "seed" => t.meta_seed,
                    "steps" => t.meta_steps,
                    "cfg" => t.meta_cfg,
                    "sampler_name" => t.meta_sampler,
                    "scheduler" => t.meta_schedule,
                    "model" => t.meta_model,
                    "size" => t.meta_resolution,
                    other => other,
                };
                rows.push((name.to_string(), v.clone()));
            }
            rows.push((t.meta_source.to_string(), source_name(m.source_kind, t).to_string()));
            rows
        }
    }
}

/// The prompt as shown: NAIS3's parts under their headings (then the whole prompt) when the
/// image has them, else the prompt alone.
pub fn prompt_text(ai: &AiMeta, t: &Strings) -> String {
    let parts = match ai {
        AiMeta::NovelAi(m) => m.prompt_parts.as_ref(),
        _ => None,
    };
    let Some(parts) = parts else { return ai.prompt().to_string() };
    let mut sections: Vec<String> = [
        (t.meta_part_base, &parts.base),
        (t.meta_part_additional, &parts.additional),
        (t.meta_part_detail, &parts.detail),
    ]
    .into_iter()
    .filter(|(_, text)| !text.is_empty())
    .map(|(head, text)| format!("{head}\n{text}"))
    .collect();
    if !ai.prompt().is_empty() {
        sections.push(format!("{}\n{}", t.meta_part_full, ai.prompt()));
    }
    sections.join("\n\n")
}

/// NovelAI V4 characters: `#1 (0.30, 0.50)` with the prompt and the UC under it. Empty when
/// there are none.
pub fn characters_text(ai: &AiMeta, t: &Strings) -> String {
    let AiMeta::NovelAi(m) = ai else { return String::new() };
    m.character_prompts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut head = format!("#{}", i + 1);
            if let Some((x, y)) = c.center {
                head.push_str(&format!(" ({x:.2}, {y:.2})"));
            }
            let mut lines = vec![head, format!("{}: {}", t.meta_char_positive, c.prompt)];
            if !c.negative_prompt.is_empty() {
                lines.push(format!("{}: {}", t.meta_char_negative, c.negative_prompt));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The settings as `Name: value` lines (the Copy params button).
pub fn params_text(ai: &AiMeta, t: &Strings) -> String {
    ai_rows(ai, t).into_iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n")
}

fn exif_name(f: ExifField, t: &Strings) -> &'static str {
    match f {
        ExifField::Make => t.meta_make,
        ExifField::Model => t.meta_model_camera,
        ExifField::Lens => t.meta_lens,
        ExifField::DateTaken => t.meta_date_taken,
        ExifField::Exposure => t.meta_exposure,
        ExifField::FNumber => t.meta_f_number,
        ExifField::Iso => t.meta_iso,
        ExifField::FocalLength => t.meta_focal_length,
        ExifField::Software => t.meta_software,
        ExifField::Artist => t.meta_artist,
        ExifField::Copyright => t.meta_copyright,
        ExifField::Gps => t.meta_gps,
        ExifField::Altitude => t.meta_altitude,
    }
}

fn orientation_text(o: Orientation, t: &Strings) -> String {
    let rotated = |deg: &str| fill(t.meta_rotated, &[("degrees", deg)]);
    let mirrored = |deg: &str| fill(t.meta_rotated_mirrored, &[("degrees", deg)]);
    match o {
        Orientation::Normal => t.meta_upright.to_string(),
        Orientation::FlipH => t.meta_mirrored.to_string(),
        Orientation::Rotate180 => rotated("180"),
        Orientation::FlipV => mirrored("180"),
        Orientation::Transpose => mirrored("270"),
        Orientation::Rotate90 => rotated("90"),
        Orientation::Transverse => mirrored("90"),
        Orientation::Rotate270 => rotated("270"),
    }
}

pub fn hdr_name(h: Option<HdrKind>, t: &Strings) -> &'static str {
    match h {
        None => t.meta_sdr,
        Some(HdrKind::Pq) => t.meta_hdr_pq,
        Some(HdrKind::Hlg) => t.meta_hdr_hlg,
        Some(HdrKind::GainMap) => t.meta_hdr_gain,
        Some(HdrKind::Float) => t.meta_hdr_float,
    }
}

/// `1234567` as `1,234,567`.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The File · EXIF tab: the file, the picture, then the camera fields.
pub fn file_report(meta: &Metadata, path: &Path, t: &Strings) -> String {
    let info = &meta.info;
    let mut out = String::new();
    let mut section = |title: &str, rows: Vec<(&str, String)>| {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("[{title}]\n"));
        for (k, v) in rows {
            out.push_str(&format!("{k}: {v}\n"));
        }
    };
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
    let mut file = vec![(t.meta_name, name), (t.meta_path, path.display().to_string())];
    if let Some(size) = meta.file_size {
        let text = fill(t.meta_bytes, &[("size", &crate::batch::bytes_text(size)), ("bytes", &grouped(size))]);
        file.push((t.meta_file_size, text));
    }
    file.push((t.meta_format, info.format.name().to_string()));
    file.push((t.meta_decoder, info.codec.to_string()));
    section(t.meta_section_file, file);
    let (w, h) = info.display_size();
    let mut image = vec![
        (t.meta_dimensions, format!("{w} × {h}")),
        (t.meta_bit_depth, fill(t.meta_bits, &[("bits", &info.bits_per_channel.to_string())])),
        (t.meta_alpha, if info.has_alpha { t.meta_yes } else { t.meta_no }.to_string()),
    ];
    if let Some(n) = info.frame_count.filter(|n| *n > 1) {
        image.push((t.meta_frames, n.to_string()));
    }
    image.push((t.meta_orientation, orientation_text(info.orientation, t)));
    let icc = match (&info.icc_profile, &meta.icc_description) {
        (_, Some(d)) => d.clone(),
        (Some(_), None) => t.meta_icc_unnamed.to_string(),
        (None, None) => t.meta_icc_none.to_string(),
    };
    image.push((t.meta_icc, icc));
    image.push((t.meta_hdr, hdr_name(meta.hdr, t).to_string()));
    section(t.meta_section_image, image);
    let exif: Vec<(&str, String)> = meta.exif.iter().map(|(f, v)| (exif_name(*f, t), v.clone())).collect();
    if exif.is_empty() {
        section(t.meta_section_exif, vec![]);
        out.push_str(t.meta_no_exif);
        out.push('\n');
    } else {
        section(t.meta_section_exif, exif);
    }
    out.trim_end().to_string()
}

/// The Raw tab: every text entry (JSON pretty-printed) under its key and where it was found,
/// then the XMP packet.
pub fn raw_report(meta: &Metadata, t: &Strings) -> String {
    let mut blocks: Vec<String> =
        meta.text.iter().map(|e| format!("── {} ({}) ──\n{}", e.key, e.origin.name(), e.display_value())).collect();
    if let Some(xmp) = &meta.xmp {
        blocks.push(format!("── XMP ──\n{xmp}"));
    }
    if blocks.is_empty() {
        return t.meta_raw_none.to_string();
    }
    blocks.join("\n\n")
}

/// Line breaks as an edit control wants them (`\r\n`), whatever the text had.
pub fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{EN, KO};
    use iv_codec::ai_meta::{CharacterPrompt, PromptParts, VibeEntry, parse_webui};
    use iv_codec::metadata::{TextEntry, TextOrigin};
    use iv_core::{FormatId, ImageInfo};

    fn novelai() -> AiMeta {
        AiMeta::NovelAi(Box::new(NovelAiMeta {
            source_kind: MetaSource::StealthAlpha,
            prompt: "2girls, masterpiece".into(),
            prompt_parts: Some(PromptParts {
                base: "2girls".into(),
                additional: String::new(),
                detail: "sunset".into(),
            }),
            negative_prompt: "lowres".into(),
            character_prompts: vec![
                CharacterPrompt {
                    prompt: "girl, red hair".into(),
                    negative_prompt: "extra arms".into(),
                    center: Some((0.3, 0.5)),
                },
                CharacterPrompt { prompt: "girl, blue hair".into(), negative_prompt: String::new(), center: None },
            ],
            model: Some("NovelAI Diffusion V4.5 4BDE2A90".into()),
            software: Some("NovelAI".into()),
            seed: Some(3_141_592_653),
            steps: Some(28),
            cfg_scale: Some(5.5),
            cfg_rescale: Some(0.0),
            sampler: Some("k_euler_ancestral".into()),
            noise_schedule: Some("karras".into()),
            width: Some(832),
            height: Some(1216),
            variety: true,
            smea: Some(false),
            smea_dyn: Some(false),
            use_coords: true,
            quality_toggle: Some(true),
            uc_preset: Some(3),
            transparent_bg: None,
            vibes: vec![VibeEntry { strength: Some(0.6), info_extracted: Some(1.0) }],
            raw_json: None,
        }))
    }

    #[test]
    fn novelai_settings_rows_in_both_languages() {
        let rows = ai_rows(&novelai(), &EN);
        let get = |k: &str| rows.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("Generator"), Some("NovelAI"));
        assert_eq!(get("Model"), Some("NovelAI Diffusion V4.5 4BDE2A90"));
        assert_eq!(get("Seed"), Some("3141592653"));
        assert_eq!(get("CFG (guidance)"), Some("5.5"));
        assert_eq!(get("CFG rescale"), Some("0"));
        assert_eq!(get("Resolution"), Some("832 × 1216"));
        assert_eq!(get("Variety+"), Some("on"));
        assert_eq!(get("SMEA / DYN"), Some("off / off"));
        assert_eq!(get("UC preset"), Some("Human Focus"));
        assert_eq!(get("Quality tags"), Some("on"));
        assert_eq!(get("Character positions"), Some("on"));
        assert_eq!(get("Vibe transfer"), Some("#1 strength 0.6 · info 1"));
        assert_eq!(get("Found in"), Some("Stealth alpha LSB"));
        assert_eq!(rows.last().unwrap().0, "Found in");
        let ko = ai_rows(&novelai(), &KO);
        assert!(ko.contains(&("시드".into(), "3141592653".into())));
        assert!(ko.contains(&("정보 출처".into(), "스텔스 알파 LSB".into())));
        assert_eq!(params_text(&novelai(), &EN).lines().nth(2), Some("Seed: 3141592653"));
        assert_eq!(summary(&novelai(), &EN), "NovelAI · Stealth alpha LSB");
    }

    #[test]
    fn prompts_show_nais3_parts_and_characters_with_their_positions() {
        let ai = novelai();
        assert_eq!(prompt_text(&ai, &EN), "[Fixed]\n2girls\n\n[Detail]\nsunset\n\n[Full prompt]\n2girls, masterpiece");
        assert_eq!(
            characters_text(&ai, &EN),
            "#1 (0.30, 0.50)\nPrompt: girl, red hair\nUC: extra arms\n\n#2\nPrompt: girl, blue hair"
        );
        // WebUI: the prompt alone, no characters, its own settings as rows
        let webui = AiMeta::WebUi(
            parse_webui("a cat\nNegative prompt: dog\nSteps: 20, Seed: 5", MetaSource::PngChunks).unwrap(),
        );
        assert_eq!(prompt_text(&webui, &EN), "a cat");
        assert_eq!(webui.negative_prompt(), "dog");
        assert_eq!(characters_text(&webui, &EN), "");
        let rows = ai_rows(&webui, &EN);
        assert_eq!(rows[0], ("Generator".into(), "Stable Diffusion WebUI".into()));
        assert!(rows.contains(&("Seed".into(), "5".into())));
    }

    fn photo() -> Metadata {
        let info = ImageInfo {
            format: FormatId::Jpeg,
            codec: "zune-jpeg",
            width: 4000,
            height: 3000,
            frame_count: Some(1),
            has_alpha: false,
            bits_per_channel: 8,
            orientation: Orientation::Rotate90,
            icc_profile: None,
            exif: None,
        };
        let mut m = Metadata::build(info, Some(1_234_567), Default::default(), None, || None);
        m.exif = vec![(ExifField::Make, "Canon".into()), (ExifField::FNumber, "f/2.8".into())];
        m.icc_description = Some("Display P3".into());
        m
    }

    #[test]
    fn the_file_report_lists_the_file_the_picture_and_the_camera() {
        let r = file_report(&photo(), Path::new(r"C:\pics\a.jpg"), &EN);
        for line in [
            "[File]",
            "Name: a.jpg",
            r"Path: C:\pics\a.jpg",
            "File size: 1.2 MB (1,234,567 bytes)",
            "Format: JPEG",
            "Decoder: zune-jpeg",
            "[Image]",
            "Dimensions: 3000 × 4000",
            "Bit depth: 8-bit per channel",
            "Alpha: no",
            "Orientation: rotated 90°",
            "Colour profile: Display P3",
            "Dynamic range: SDR",
            "[Camera (EXIF)]",
            "Camera make: Canon",
            "F-number: f/2.8",
        ] {
            assert!(r.lines().any(|l| l == line), "{line:?} missing in\n{r}");
        }
        let mut bare = photo();
        bare.exif.clear();
        bare.hdr = Some(HdrKind::GainMap);
        let r = file_report(&bare, Path::new("b.jpg"), &KO);
        assert!(r.contains("EXIF 정보 없음") && r.contains("다이내믹 레인지: Ultra HDR (게인 맵)"), "{r}");
    }

    #[test]
    fn raw_report_pretty_prints_json_and_lists_xmp() {
        let mut m = photo();
        assert_eq!(raw_report(&m, &EN), "The file holds no text metadata");
        m.text.push(TextEntry::new("Comment", r#"{"prompt":"cat","seed":1}"#, TextOrigin::PngText));
        m.xmp = Some("<x:xmpmeta/>".into());
        assert_eq!(
            raw_report(&m, &EN),
            "── Comment (PNG tEXt) ──\n{\n  \"prompt\": \"cat\",\n  \"seed\": 1\n}\n\n── XMP ──\n<x:xmpmeta/>"
        );
        assert_eq!(crlf("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(999), "999");
    }
}
