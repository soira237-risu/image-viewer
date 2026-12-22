//! The batch conversion window's logic, without the window: what the form's fields mean as a
//! conversion plan, which fields apply to which format, the rows of the file list, and how
//! progress and previews are worded.

use std::path::{Path, PathBuf};

use iv_codec::encode::{EncodeOptions, Encoders, OptionKind, OptionSpec};
use iv_core::FormatId;
use iv_pipeline::archive;
use iv_pipeline::batch::{BatchEvent, BatchPlan, Failure, Found, ItemOutcome, Preview, Shape, Summary};
use iv_pipeline::export::ExportOutcome;

use crate::i18n::{Strings, fill};

/// Most files converted at once that the form accepts.
pub const MAX_JOBS: usize = 64;
/// Most options of its own (besides quality and lossless) a format can have: the window has a
/// row for each.
pub const MAX_EXTRAS: usize = 6;
/// The window's fields as the user left them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    /// A folder, an archive or a single file.
    pub source: String,
    /// Empty: next to each source.
    pub out_dir: String,
    pub recursive: bool,
    pub keep_tree: bool,
    pub format: FormatId,
    /// Empty: the format's own default.
    pub quality: String,
    pub lossless: bool,
    /// Empty or 0: no scaling.
    pub max_side: String,
    /// Empty or 0: one per processor.
    pub jobs: String,
    pub keep_metadata: bool,
    pub overwrite: bool,
    /// The format's own options ([`FormatChoice::extras`]) by key, as their rows have them: a
    /// number as typed (empty: the default), `true` or `false`, or a choice's value.
    pub options: Vec<(String, String)>,
}

/// A format the window offers, and which of its fields the format has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatChoice {
    pub format: FormatId,
    pub quality: bool,
    pub lossless: bool,
    /// Everything its encoder takes.
    pub options: &'static [OptionSpec],
}

/// Options with a field of their own in the window, whatever the format.
fn is_common(key: &str) -> bool {
    matches!(key, "quality" | "lossless")
}

impl FormatChoice {
    /// The options only this format has (AVIF's speed, JPEG XL's effort…), in the encoder's
    /// order: each gets a row under the quality.
    pub fn extras(&self) -> impl Iterator<Item = &'static OptionSpec> {
        self.options.iter().filter(|o| !is_common(o.key))
    }
}

/// How the window words an option of a format: its label, and for a number what follows the
/// field (which end of the range is which).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionText {
    pub label: &'static str,
    pub hint: &'static str,
}

/// The wording of the option `key`. `None` for one the window has no words for: it is then
/// shown under the encoder's own (English) label.
pub fn option_text(key: &str, t: &Strings) -> Option<OptionText> {
    let (label, hint) = match key {
        "speed" => (t.opt_avif_speed, t.opt_avif_speed_hint),
        "depth" => (t.opt_depth, ""),
        "subsampling" => (t.opt_subsampling, ""),
        "alpha_quality" => (t.opt_alpha_quality, t.opt_alpha_quality_hint),
        "progressive" => (t.opt_progressive, ""),
        "decoding_speed" => (t.opt_decoding_speed, t.opt_decoding_speed_hint),
        "photon_noise" => (t.opt_photon_noise, t.opt_photon_noise_hint),
        "effort" => (t.opt_jxl_effort, t.opt_jxl_effort_hint),
        "lossless_jpeg" => (t.opt_lossless_jpeg, ""),
        "modular" => (t.opt_modular, ""),
        "compression" => (t.opt_compression, ""),
        _ => return None,
    };
    Some(OptionText { label, hint })
}

/// How the window words `value` of the choice `key`; the value itself where it has no words.
pub fn choice_text(key: &str, value: &'static str, t: &Strings) -> &'static str {
    match (key, value) {
        (_, "auto") => t.choice_auto,
        ("compression", "fast") => t.choice_fast,
        ("compression", "default") => t.choice_default,
        ("compression", "best") => t.choice_best,
        ("depth", "8") => t.choice_8bit,
        ("depth", "10") => t.choice_10bit,
        // how many colour samples there are for four of brightness, in two rows
        ("subsampling", "444") => "4:4:4",
        ("subsampling", "422") => "4:2:2",
        ("subsampling", "420") => "4:2:0",
        // the names of JPEG XL's two coding tools
        ("modular", "vardct") => "VarDCT",
        ("modular", "modular") => "Modular",
        _ => value,
    }
}

/// What an option's row starts on: the encoder's default, in the form [`Form::options`] takes.
pub fn default_value(spec: &OptionSpec) -> String {
    match spec.kind {
        OptionKind::Int { default, .. } => default.to_string(),
        OptionKind::Bool { default } => default.to_string(),
        OptionKind::Choice { values, default } => values.get(default).copied().unwrap_or_default().to_string(),
    }
}

/// Every format that can be written, in the encoders' order.
pub fn formats(encoders: &Encoders) -> Vec<FormatChoice> {
    encoders
        .all()
        .map(|e| {
            let has = |key: &str| e.options().iter().any(|o| o.key == key);
            FormatChoice {
                format: e.info().format,
                quality: has("quality"),
                lossless: has("lossless"),
                options: e.options(),
            }
        })
        .collect()
}

/// The format the window starts on: WebP (small files, every kind of image), else the first.
pub fn default_format(choices: &[FormatChoice]) -> usize {
    choices.iter().position(|c| c.format == FormatId::Webp).unwrap_or(0)
}

/// Which fields can be changed now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Enabled {
    /// Everything that describes the conversion, and Start.
    pub form: bool,
    pub quality: bool,
    pub lossless: bool,
    pub keep_tree: bool,
    pub stop: bool,
}

/// While a conversion runs only Stop works. Otherwise quality is for formats that have it and
/// are not being written losslessly, and the folder structure matters only with an output folder.
pub fn enabled(choice: Option<FormatChoice>, lossless_checked: bool, out_dir: &str, running: bool) -> Enabled {
    let c = choice.unwrap_or(FormatChoice { format: FormatId::Png, quality: false, lossless: false, options: &[] });
    Enabled {
        form: !running,
        quality: !running && c.quality && !(c.lossless && lossless_checked),
        lossless: !running && c.lossless,
        keep_tree: !running && !clean_path(out_dir).is_empty(),
        stop: running,
    }
}

/// Why a conversion cannot start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormError {
    NoSource,
    SourceMissing(String),
    /// The source is an archive: its pages have no folder to be written next to.
    ArchiveNeedsOutput,
    NotWritable(FormatId),
    Options(String),
}

impl FormError {
    pub fn message(&self, t: &Strings) -> String {
        match self {
            FormError::NoSource => t.batch_no_source.to_string(),
            FormError::SourceMissing(path) => fill(t.batch_source_missing, &[("path", path)]),
            FormError::ArchiveNeedsOutput => t.batch_archive_needs_output.to_string(),
            FormError::NotWritable(format) => fill(t.cannot_write_format, &[("format", &format.to_string())]),
            FormError::Options(e) => fill(t.batch_not_started, &[("error", e)]),
        }
    }
}

/// A path as typed or pasted: without the spaces around it and the quotes Explorer's "Copy as
/// path" puts on.
fn clean_path(text: &str) -> &str {
    let t = text.trim();
    t.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(t).trim()
}

/// A number field: empty is `None`; anything that is not a number is `None` too (the fields
/// take digits only).
fn number(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// The source and the output folder as typed: what is listed and converted, and what is left
/// out of the listing. The source must be there. An output folder typed as a relative path
/// (`converted`) is below the source folder (an archive's folder), not wherever the viewer was
/// started from.
pub fn folders(source: &str, out_dir: &str) -> Result<(PathBuf, Option<PathBuf>), FormError> {
    let source = clean_path(source);
    if source.is_empty() {
        return Err(FormError::NoSource);
    }
    let source = PathBuf::from(source);
    // a page inside an archive (the image being viewed) is not on disk itself: its archive is
    let page_of = archive::split(&source).map(|(archive, _)| archive);
    if !source.exists() && page_of.is_none() {
        return Err(FormError::SourceMissing(source.display().to_string()));
    }
    let base = if source.is_dir() {
        source.clone()
    } else {
        page_of.as_deref().unwrap_or(&source).parent().map(Path::to_path_buf).unwrap_or_default()
    };
    let out = Some(clean_path(out_dir)).filter(|s| !s.is_empty()).map(|s| {
        let p = PathBuf::from(s);
        if p.is_relative() { base.join(p) } else { p }
    });
    Ok((source, out))
}

/// The conversion `form` describes.
pub fn plan(form: &Form, encoders: &Encoders) -> Result<BatchPlan, FormError> {
    let (source, out_dir) = folders(&form.source, &form.out_dir)?;
    let in_archive = (source.is_file() && archive::is_archive(&source)) || archive::split(&source).is_some();
    if out_dir.is_none() && in_archive {
        return Err(FormError::ArchiveNeedsOutput);
    }
    let encoder = encoders.for_format(form.format).ok_or(FormError::NotWritable(form.format))?;
    let has = |key: &str| encoder.options().iter().any(|o| o.key == key);
    let mut pairs = Vec::new();
    if has("lossless") && form.lossless {
        pairs.push("lossless=true".to_string());
    } else if has("quality")
        && let Some(q) = number(&form.quality)
    {
        pairs.push(format!("quality={}", q.clamp(1, 100)));
    }
    // the format's own options: a number outside its range is brought into it, an empty field
    // is the default, and what was left from another format is not this one's
    for spec in encoder.options().iter().filter(|o| !is_common(o.key)) {
        let Some((_, value)) = form.options.iter().find(|(key, _)| key == spec.key) else { continue };
        let value = value.trim();
        match spec.kind {
            OptionKind::Int { min, max, .. } => {
                if let Some(n) = number(value) {
                    let n = i64::try_from(n).unwrap_or(i64::MAX).clamp(min, max);
                    pairs.push(format!("{}={n}", spec.key));
                }
            }
            _ if !value.is_empty() => pairs.push(format!("{}={value}", spec.key)),
            _ => {}
        }
    }
    let options = EncodeOptions::parse(encoder.options(), &pairs).map_err(FormError::Options)?;
    Ok(BatchPlan {
        inputs: vec![source],
        recursive: form.recursive,
        keep_tree: form.keep_tree && out_dir.is_some(),
        out_dir,
        format: form.format,
        options,
        ops: Vec::new(),
        max_side: number(&form.max_side).filter(|n| *n > 0).map(|n| n.min(u64::from(u32::MAX)) as u32),
        keep_metadata: form.keep_metadata,
        overwrite: form.overwrite,
        jobs: number(&form.jobs).map_or(0, |n| (n as usize).min(MAX_JOBS)),
    })
}

/// What the window starts on for the image at `current`: its folder, or the archive it is a page
/// of; and the output folder, which for an archive (whose pages have no folder of their own) is
/// the archive's folder, where the pages go under the archive's name.
pub fn start_folders(current: Option<&Path>) -> (String, String) {
    let Some(path) = current else { return (String::new(), String::new()) };
    let text = |p: Option<&Path>| p.map(|p| p.display().to_string()).unwrap_or_default();
    match archive::split(path) {
        Some((archive, _)) => (text(Some(&archive)), text(archive.parent())),
        None => (text(path.parent()), String::new()),
    }
}

/// What the window starts on to convert the image at `current` alone: that file, written next
/// to it; a page of an archive (which has no folder of its own) goes to the archive's folder.
pub fn start_file(current: &Path) -> (String, String) {
    let text = |p: &Path| p.display().to_string();
    match archive::split(current) {
        Some((archive, _)) => (text(current), archive.parent().map(text).unwrap_or_default()),
        None => (text(current), String::new()),
    }
}

/// How far a conversion has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// The files are counted (before that the total is not known).
    pub listed: bool,
    pub total: usize,
    pub converted: usize,
    pub skipped: usize,
    /// Files that failed, and inputs that could not be listed.
    pub failed: usize,
    /// Of `failed`, the inputs that could not be listed (they are not among the files).
    pub unlisted: usize,
}

impl Progress {
    /// Files gone through, whatever became of them.
    pub fn done(&self) -> usize {
        (self.converted + self.skipped + self.failed - self.unlisted).min(self.total)
    }

    pub fn apply(&mut self, event: &BatchEvent) {
        match event {
            BatchEvent::Listed { files } => {
                self.listed = true;
                self.total = files.len();
            }
            BatchEvent::ListFailed { .. } => {
                self.failed += 1;
                self.unlisted += 1;
            }
            BatchEvent::Item { outcome, .. } => match outcome {
                ItemOutcome::Converted(_) => self.converted += 1,
                ItemOutcome::Skipped => self.skipped += 1,
                ItemOutcome::Failed(_) => self.failed += 1,
            },
        }
    }
}

fn counts(template: &str, total: usize, done: usize, c: usize, s: usize, f: usize) -> String {
    fill(
        template,
        &[
            ("done", &done.to_string()),
            ("total", &total.to_string()),
            ("converted", &c.to_string()),
            ("skipped", &s.to_string()),
            ("failed", &f.to_string()),
        ],
    )
}

/// The status line while a conversion runs.
pub fn progress_text(p: &Progress, t: &Strings) -> String {
    if !p.listed {
        return t.batch_listing.to_string();
    }
    counts(t.batch_progress, p.total, p.done(), p.converted, p.skipped, p.failed)
}

/// The status line (and the title bar's notice) when a conversion has ended.
pub fn summary_text(s: &Summary, t: &Strings) -> String {
    if s.total == 0 && s.failed == 0 {
        return t.batch_no_images.to_string();
    }
    let template = if s.not_started > 0 { t.batch_stopped } else { t.batch_done };
    let text = counts(template, s.total, s.total - s.not_started, s.converted, s.skipped, s.failed);
    fill(&text, &[("left", &s.not_started.to_string()), ("seconds", &format!("{:.1}", s.elapsed.as_secs_f64()))])
}

/// A size in bytes as Explorer writes it: `812 B`, `85 KB`, `1.2 MB`, `3.4 GB`.
pub fn bytes_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    // three digits at most: 1.2, 12.3, 123
    if value < 100.0 { format!("{value:.1} {}", UNITS[unit]) } else { format!("{value:.0} {}", UNITS[unit]) }
}

/// What has become of a file of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowState {
    /// Not converted (yet).
    Waiting,
    /// Converted into a file of `bytes` (`None`: not reported); `lossless` when the JPEG data
    /// was kept as it is.
    Converted { bytes: Option<u64>, lossless: bool },
    /// The output was there already.
    Skipped,
    /// Why it failed, in the window's language.
    Failed(String),
}

/// A line of the file list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub path: PathBuf,
    /// The file as the list names it: its path below the folder being converted.
    pub name: String,
    pub len: Option<u64>,
    pub state: RowState,
}

/// The list for `files`, nothing converted yet.
pub fn rows(files: &[Found]) -> Vec<Row> {
    files
        .iter()
        .map(|f| Row { path: f.path.clone(), name: f.rel.display().to_string(), len: f.len, state: RowState::Waiting })
        .collect()
}

/// What a finished file's row says.
pub fn row_state(outcome: &ItemOutcome, t: &Strings) -> RowState {
    match outcome {
        ItemOutcome::Skipped => RowState::Skipped,
        ItemOutcome::Failed(f) => RowState::Failed(match f {
            Failure::SameOutput { other } => fill(t.batch_same_output, &[("other", &other.display().to_string())]),
            Failure::NeedsOutputFolder => t.batch_archive_needs_output.to_string(),
            Failure::Error(e) => e.clone(),
        }),
        ItemOutcome::Converted(done) => {
            let (bytes, lossless) = match done {
                ExportOutcome::LosslessOrientation => (None, true),
                ExportOutcome::JpegRecompressed { bytes } | ExportOutcome::JpegRebuilt { bytes } => {
                    (Some(*bytes), true)
                }
                ExportOutcome::Encoded { bytes, .. } => (Some(*bytes), false),
            };
            RowState::Converted { bytes: bytes.map(|b| b as u64), lossless }
        }
    }
}

/// The status column of a row.
pub fn state_text(state: &RowState, t: &Strings) -> String {
    match state {
        RowState::Waiting => String::new(),
        RowState::Skipped => t.batch_row_skipped.to_string(),
        RowState::Failed(reason) => fill(t.batch_row_failed, &[("reason", reason)]),
        RowState::Converted { bytes, lossless } => {
            let done = if *lossless { t.batch_row_done_lossless } else { t.batch_row_done };
            match bytes {
                Some(b) => format!("{done} · {}", bytes_text(*b)),
                None => done.to_string(),
            }
        }
    }
}

/// The line above the list: how many images, and how much they weigh together (left out when
/// no file's size is known, as for an archive's pages).
pub fn files_summary(rows: &[Row], t: &Strings) -> String {
    if rows.is_empty() {
        return t.batch_no_images.to_string();
    }
    let count = fill(t.batch_files, &[("count", &rows.len().to_string())]);
    let sizes: Vec<u64> = rows.iter().filter_map(|r| r.len).collect();
    if sizes.is_empty() { count } else { format!("{count} · {}", bytes_text(sizes.iter().sum())) }
}

/// An input that could not be listed, for the line above the list.
pub fn list_failure_text(path: &Path, error: &str, t: &Strings) -> String {
    fill(t.batch_list_failed, &[("path", &path.display().to_string()), ("error", error)])
}

fn shape_text(shape: &Shape) -> String {
    let size = format!("{}×{} · {}", shape.width, shape.height, shape.format);
    match shape.bytes {
        Some(b) => format!("{size} · {}", bytes_text(b)),
        None => size,
    }
}

/// The two lines under a preview: the file as it is, and (for a preview of the conversion) what
/// it becomes, with its size as a share of the original's.
pub fn preview_lines(preview: &Preview, t: &Strings) -> (String, String) {
    let source = fill(t.batch_preview_source, &[("shape", &shape_text(&preview.source))]);
    let Some(result) = &preview.result else { return (source, String::new()) };
    let mut text = fill(t.batch_preview_result, &[("shape", &shape_text(result))]);
    if let (Some(after), Some(before)) = (result.bytes, preview.source.bytes.filter(|b| *b > 0)) {
        text.push_str(&format!(" ({:.0}%)", after as f64 * 100.0 / before as f64));
    }
    (source, text)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::i18n::{EN, KO};
    use iv_pipeline::batch::Item;

    fn form(source: &Path) -> Form {
        Form {
            source: source.display().to_string(),
            out_dir: String::new(),
            recursive: true,
            keep_tree: true,
            format: FormatId::Webp,
            quality: "82".into(),
            lossless: false,
            max_side: String::new(),
            jobs: String::new(),
            keep_metadata: true,
            overwrite: false,
            options: Vec::new(),
        }
    }

    fn options(format: FormatId, pairs: &[&str]) -> EncodeOptions {
        let enc = Encoders::default();
        let pairs: Vec<String> = pairs.iter().map(|p| p.to_string()).collect();
        EncodeOptions::parse(enc.for_format(format).unwrap().options(), &pairs).unwrap()
    }

    #[test]
    fn the_form_becomes_the_plan_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let enc = Encoders::default();
        let p = plan(&form(dir.path()), &enc).unwrap();
        assert_eq!(p.inputs, [dir.path().to_path_buf()]);
        assert_eq!((p.out_dir.clone(), p.keep_tree), (None, false), "no tree to keep without an output folder");
        assert_eq!((p.format, p.max_side, p.jobs), (FormatId::Webp, None, 0));
        assert_eq!(p.options, options(FormatId::Webp, &["quality=82"]));
        assert!(p.recursive && p.keep_metadata && !p.overwrite && p.ops.is_empty());

        let mut f = form(dir.path());
        // pasted from Explorer's "Copy as path", with a stray space
        f.source = format!(" \"{}\" ", dir.path().display());
        f.out_dir = " D:\\out ".into();
        f.max_side = "1920".into();
        f.jobs = "3".into();
        f.lossless = true;
        f.overwrite = true;
        let p = plan(&f, &enc).unwrap();
        assert_eq!(p.inputs, [dir.path().to_path_buf()]);
        assert_eq!((p.out_dir.clone(), p.keep_tree), (Some(PathBuf::from("D:\\out")), true));
        assert_eq!((p.max_side, p.jobs, p.overwrite), (Some(1920), 3, true));
        assert_eq!(p.options, options(FormatId::Webp, &["lossless=true"]), "lossless leaves the quality out");

        // numbers out of range are brought into it, empty ones are the defaults
        f.lossless = false;
        f.quality = "500".into();
        f.jobs = "9999".into();
        f.max_side = "0".into();
        let p = plan(&f, &enc).unwrap();
        assert_eq!(p.options, options(FormatId::Webp, &["quality=100"]));
        assert_eq!((p.jobs, p.max_side), (MAX_JOBS, None));
        f.quality = String::new();
        assert_eq!(plan(&f, &enc).unwrap().options, EncodeOptions::default());
        // a format without quality or lossless ignores both
        f.format = FormatId::Bmp;
        f.quality = "50".into();
        f.lossless = true;
        assert_eq!(plan(&f, &enc).unwrap().options, EncodeOptions::default());
    }

    /// The rows under the quality: what each format has besides quality and lossless, worded in
    /// both languages, and how what they hold reaches the encoder.
    #[test]
    fn a_formats_own_options_have_rows_words_and_reach_the_plan() {
        let enc = Encoders::default();
        let choices = formats(&enc);
        let keys = |f: FormatId| -> Vec<&str> {
            choices.iter().find(|c| c.format == f).unwrap().extras().map(|o| o.key).collect()
        };
        assert_eq!(keys(FormatId::Avif), ["speed", "depth", "subsampling", "alpha_quality"]);
        assert_eq!(
            keys(FormatId::Jxl),
            ["effort", "lossless_jpeg", "modular", "progressive", "decoding_speed", "photon_noise"]
        );
        assert_eq!(keys(FormatId::Png), ["compression"]);
        assert!(keys(FormatId::Webp).is_empty() && keys(FormatId::Jpeg).is_empty());
        for c in &choices {
            assert!(c.extras().count() <= MAX_EXTRAS, "{}: more options than the window has rows", c.format);
            for spec in c.extras() {
                for t in [&KO, &EN] {
                    let text = option_text(spec.key, t).unwrap_or_else(|| panic!("{}: no words", spec.key));
                    assert!(!text.label.is_empty());
                    // a number says which end of its range is which; the others need no hint
                    assert_eq!(text.hint.is_empty(), !matches!(spec.kind, OptionKind::Int { .. }), "{}", spec.key);
                    if let OptionKind::Choice { values, .. } = spec.kind {
                        assert!(values.iter().all(|v| !choice_text(spec.key, v, t).is_empty()));
                    }
                }
                // what a row starts on is what the encoder does anyway
                let default = format!("{}={}", spec.key, default_value(spec));
                assert!(EncodeOptions::parse(c.options, &[default]).is_ok(), "{}", spec.key);
            }
        }
        assert_eq!(choice_text("depth", "10", &KO), "10비트");
        assert_eq!(choice_text("modular", "auto", &EN), "Auto");
        assert_eq!(choice_text("modular", "vardct", &KO), "VarDCT");
        assert_eq!(choice_text("subsampling", "420", &KO), "4:2:0");

        let dir = tempfile::tempdir().unwrap();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let mut f = form(dir.path());
        f.format = FormatId::Avif;
        f.quality = "60".into();
        f.options =
            vec![pair("speed", "3"), pair("depth", "10"), pair("subsampling", "420"), pair("alpha_quality", "0")];
        assert_eq!(
            plan(&f, &enc).unwrap().options,
            options(FormatId::Avif, &["quality=60", "speed=3", "depth=10", "subsampling=420", "alpha_quality=0"])
        );
        // out of range is brought into it, an empty number is the default, another format's is ignored
        f.options = vec![pair("speed", "99"), pair("alpha_quality", " "), pair("effort", "9")];
        assert_eq!(plan(&f, &enc).unwrap().options, options(FormatId::Avif, &["quality=60", "speed=10"]));
        f.format = FormatId::Jxl;
        f.lossless = true;
        f.options = vec![
            pair("effort", "0"),
            pair("lossless_jpeg", "false"),
            pair("modular", "modular"),
            pair("progressive", "true"),
            pair("decoding_speed", "9"),
            pair("photon_noise", "800"),
        ];
        let expected = [
            "lossless=true",
            "effort=1",
            "lossless_jpeg=false",
            "modular=modular",
            "progressive=true",
            "decoding_speed=4",
            "photon_noise=800",
        ];
        assert_eq!(plan(&f, &enc).unwrap().options, options(FormatId::Jxl, &expected));
        // a value no choice has is said, not swallowed
        f.options = vec![pair("modular", "squeeze")];
        assert!(matches!(plan(&f, &enc).unwrap_err(), FormError::Options(e) if e.contains("squeeze")));
    }

    #[test]
    fn a_conversion_that_cannot_start_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let enc = Encoders::default();
        let mut f = form(dir.path());
        f.source = "  ".into();
        assert_eq!(plan(&f, &enc).unwrap_err(), FormError::NoSource);
        let gone = dir.path().join("gone");
        f.source = gone.display().to_string();
        assert_eq!(plan(&f, &enc).unwrap_err(), FormError::SourceMissing(gone.display().to_string()));
        // an archive's pages need somewhere to go
        let zip = dir.path().join("book.zip");
        std::fs::write(&zip, b"PK").unwrap();
        f.source = zip.display().to_string();
        assert_eq!(plan(&f, &enc).unwrap_err(), FormError::ArchiveNeedsOutput);
        f.out_dir = dir.path().join("out").display().to_string();
        assert!(plan(&f, &enc).is_ok());
        f.format = FormatId::Heif;
        assert_eq!(plan(&f, &enc).unwrap_err(), FormError::NotWritable(FormatId::Heif));
        for t in [&KO, &EN] {
            for e in [
                FormError::NoSource,
                FormError::SourceMissing("D:\\x".into()),
                FormError::ArchiveNeedsOutput,
                FormError::NotWritable(FormatId::Heif),
                FormError::Options("bad".into()),
            ] {
                let m = e.message(t);
                assert!(!m.is_empty() && !m.contains('{'), "{e:?}: {m}");
            }
        }
    }

    #[test]
    fn fields_follow_the_format_and_a_running_conversion() {
        let choices = formats(&Encoders::default());
        let of = |f: FormatId| choices.iter().copied().find(|c| c.format == f);
        assert_eq!(choices[default_format(&choices)].format, FormatId::Webp);
        let webp = of(FormatId::Webp);
        assert_eq!(webp.map(|c| (c.quality, c.lossless, c.extras().count())), Some((true, true, 0)));
        assert_eq!(of(FormatId::Jpeg).map(|c| (c.quality, c.lossless)), Some((true, false)));
        assert_eq!(of(FormatId::Png).map(|c| (c.quality, c.lossless)), Some((false, false)));

        let e = enabled(webp, false, "", false);
        assert_eq!(e, Enabled { form: true, quality: true, lossless: true, keep_tree: false, stop: false });
        assert!(!enabled(webp, true, "", false).quality, "lossless has no quality");
        assert!(enabled(of(FormatId::Jpeg), true, "", false).quality, "a tick left from another format is ignored");
        assert!(!enabled(of(FormatId::Png), false, "", false).quality);
        assert!(enabled(webp, false, " D:\\out ", false).keep_tree);
        assert!(!enabled(webp, false, " \"\" ", false).keep_tree);
        let running = enabled(webp, false, "D:\\out", true);
        assert_eq!(running, Enabled { form: false, quality: false, lossless: false, keep_tree: false, stop: true });
    }

    #[test]
    fn the_window_starts_on_the_folder_or_archive_being_viewed() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photos").join("a.jpg");
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(&photo, b"x").unwrap();
        assert_eq!(start_folders(Some(&photo)), (photo.parent().unwrap().display().to_string(), String::new()));
        let zip = dir.path().join("book.zip");
        std::fs::write(&zip, b"PK").unwrap();
        let page = zip.join("ch1").join("001.png");
        assert_eq!(start_folders(Some(&page)), (zip.display().to_string(), dir.path().display().to_string()));
        assert_eq!(start_folders(None), (String::new(), String::new()));
    }

    /// "Convert this file": the window starts on the image itself, and the form converts that
    /// one file, also when it is a page inside an archive.
    #[test]
    fn the_window_can_start_on_the_image_alone() {
        let dir = tempfile::tempdir().unwrap();
        let enc = Encoders::default();
        let photo = dir.path().join("photos").join("a.jpg");
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(&photo, b"x").unwrap();
        let (source, out_dir) = start_file(&photo);
        assert_eq!((source.as_str(), out_dir.as_str()), (photo.display().to_string().as_str(), ""));
        let mut f = form(Path::new(&source));
        f.out_dir = out_dir;
        let p = plan(&f, &enc).unwrap();
        assert_eq!((p.inputs.clone(), p.out_dir.clone()), (vec![photo.clone()], None), "written next to it");
        let listed = iv_pipeline::batch::list(&p.inputs, p.recursive, p.out_dir.as_deref());
        assert_eq!(listed.found.iter().map(|f| &f.path).collect::<Vec<_>>(), [&photo]);
        assert_eq!(iv_pipeline::batch::destination(&listed.found[0], &p), photo.with_extension("webp"));

        // an archive's page is not on disk itself: it goes to the archive's folder
        let zip = dir.path().join("book.cbz");
        std::fs::write(&zip, b"PK").unwrap();
        let page = zip.join("ch1").join("001.png");
        let (source, out_dir) = start_file(&page);
        assert_eq!((source.clone(), out_dir.clone()), (page.display().to_string(), dir.path().display().to_string()));
        let mut f = form(Path::new(&source));
        f.out_dir = out_dir;
        let p = plan(&f, &enc).unwrap();
        assert_eq!((p.inputs.clone(), p.out_dir.clone()), (vec![page.clone()], Some(dir.path().to_path_buf())));
        let listed = iv_pipeline::batch::list(&p.inputs, p.recursive, p.out_dir.as_deref());
        assert_eq!(listed.found.len(), 1);
        assert_eq!(iv_pipeline::batch::destination(&listed.found[0], &p), dir.path().join("001.webp"));
        // a relative output folder is below the archive's folder, and a page needs one
        assert_eq!(folders(&source, "out"), Ok((page.clone(), Some(dir.path().join("out")))));
        f.out_dir = String::new();
        assert_eq!(plan(&f, &enc).unwrap_err(), FormError::ArchiveNeedsOutput);
        // a page of an archive that is not there is missing, like any file
        let gone = dir.path().join("gone.zip").join("1.png");
        assert!(matches!(folders(&gone.display().to_string(), ""), Err(FormError::SourceMissing(_))));
    }

    fn item_event(outcome: ItemOutcome) -> BatchEvent {
        let item = Item { source: PathBuf::from("in/a.png"), dest: PathBuf::from("out/a.webp") };
        BatchEvent::Item { index: 0, item, outcome, elapsed: Duration::ZERO }
    }

    #[test]
    fn progress_counts_every_file_once_and_reads_in_both_languages() {
        let mut p = Progress::default();
        assert_eq!(progress_text(&p, &EN), "Listing files…");
        assert_eq!(progress_text(&p, &KO), "파일 목록을 만드는 중…");
        p.apply(&BatchEvent::ListFailed { path: "gone.zip".into(), error: "not found".into() });
        let file = |n: usize| Found { path: format!("in/{n}.png").into(), rel: format!("{n}.png").into(), len: None };
        p.apply(&BatchEvent::Listed { files: (0..5).map(file).collect() });
        p.apply(&item_event(ItemOutcome::Converted(ExportOutcome::LosslessOrientation)));
        p.apply(&item_event(ItemOutcome::Converted(ExportOutcome::Encoded { bytes: 1, dropped_frames: 0 })));
        p.apply(&item_event(ItemOutcome::Skipped));
        p.apply(&item_event(ItemOutcome::Failed(Failure::NeedsOutputFolder)));
        assert_eq!((p.total, p.converted, p.skipped, p.failed), (5, 2, 1, 2));
        assert_eq!(progress_text(&p, &EN), "4 / 5 · converted 2 · skipped 1 · failed 2");
        assert_eq!(progress_text(&p, &KO), "4 / 5 · 변환 2 · 건너뜀 1 · 실패 2");

        let done = Summary {
            total: 40,
            converted: 30,
            skipped: 8,
            failed: 2,
            not_started: 0,
            elapsed: Duration::from_millis(12_340),
        };
        assert_eq!(summary_text(&done, &EN), "Done: converted 30, skipped 8, failed 2 (12.3 s)");
        assert_eq!(summary_text(&done, &KO), "끝남: 변환 30, 건너뜀 8, 실패 2 (12.3초)");
        let stopped = Summary { not_started: 25, converted: 5, ..done };
        assert_eq!(summary_text(&stopped, &EN), "Stopped: converted 5, skipped 8, failed 2, not started 25");
        assert_eq!(summary_text(&stopped, &KO), "중단됨: 변환 5, 건너뜀 8, 실패 2, 남음 25");
        assert_eq!(summary_text(&Summary::default(), &EN), "No images to convert");
        // an input that could not be read is not "no images": the failure is counted
        let unreadable = Summary { failed: 1, ..Summary::default() };
        assert_eq!(summary_text(&unreadable, &EN), "Done: converted 0, skipped 0, failed 1 (0.0 s)");
    }

    #[test]
    fn sizes_read_as_in_explorer() {
        for (bytes, text) in [
            (0, "0 B"),
            (812, "812 B"),
            (1024, "1.0 KB"),
            (87_040, "85.0 KB"),
            (150_000, "146 KB"),
            (1_258_291, "1.2 MB"),
            (3_650_722_201, "3.4 GB"),
        ] {
            assert_eq!(bytes_text(bytes), text);
        }
    }

    #[test]
    fn rows_name_files_below_the_folder_and_say_what_became_of_them() {
        let files = [
            Found { path: "D:/in/a.png".into(), rel: "a.png".into(), len: Some(2048) },
            Found { path: "D:/in/ch1/b.jpg".into(), rel: PathBuf::from("ch1").join("b.jpg"), len: Some(1_048_576) },
        ];
        let list = rows(&files);
        assert_eq!(list[0].name, "a.png");
        assert_eq!(list[1].name.replace('\\', "/"), "ch1/b.jpg");
        assert_eq!((list[1].path.clone(), list[1].len), (PathBuf::from("D:/in/ch1/b.jpg"), Some(1_048_576)));
        assert!(list.iter().all(|r| r.state == RowState::Waiting));
        assert_eq!(files_summary(&list, &EN), "2 images · 1.0 MB");
        assert_eq!(files_summary(&list, &KO), "이미지 2개 · 1.0 MB");
        assert_eq!(files_summary(&[], &EN), "No images to convert");
        // an archive's pages have no size of their own
        let pages = rows(&[Found { path: "b.zip/1.png".into(), rel: "b/1.png".into(), len: None }]);
        assert_eq!(files_summary(&pages, &EN), "1 images");

        let state = |o: ItemOutcome, t: &Strings| state_text(&row_state(&o, t), t);
        assert_eq!(state_text(&RowState::Waiting, &EN), "");
        let encoded = ItemOutcome::Converted(ExportOutcome::Encoded { bytes: 87_040, dropped_frames: 0 });
        assert_eq!(state(encoded.clone(), &EN), "Done · 85.0 KB");
        assert_eq!(state(encoded, &KO), "완료 · 85.0 KB");
        let kept = ItemOutcome::Converted(ExportOutcome::JpegRecompressed { bytes: 2048 });
        assert_eq!(state(kept, &EN), "Done (lossless) · 2.0 KB");
        assert_eq!(state(ItemOutcome::Converted(ExportOutcome::LosslessOrientation), &KO), "완료 (무손실)");
        assert_eq!(state(ItemOutcome::Skipped, &EN), "Skipped (already there)");
        let broken = ItemOutcome::Failed(Failure::Error("bad header".into()));
        assert_eq!(state(broken, &EN), "Failed: bad header");
        for t in [&KO, &EN] {
            let same = ItemOutcome::Failed(Failure::SameOutput { other: PathBuf::from("in/a.jpg") });
            let line = state(same, t);
            assert!(line.contains("a.jpg") && !line.contains('{'), "{line}");
            assert!(!state(ItemOutcome::Failed(Failure::NeedsOutputFolder), t).contains('{'));
            assert!(list_failure_text(Path::new("D:\\gone"), "not found", t).contains("D:\\gone"));
        }
    }

    #[test]
    fn a_preview_is_described_as_it_is_and_as_converted() {
        let image = iv_core::ImageBuf::new(1, 1, iv_core::PixelFormat::Rgba8, vec![0; 4]).unwrap();
        let source = Shape { width: 2000, height: 1300, format: FormatId::Png, bytes: Some(1_258_291) };
        let plain = Preview { image: image.clone(), source, result: None };
        assert_eq!(preview_lines(&plain, &EN), ("Original: 2000×1300 · PNG · 1.2 MB".to_string(), String::new()));
        let result = Shape { width: 1000, height: 650, format: FormatId::Webp, bytes: Some(87_040) };
        let converted = Preview { image: image.clone(), source, result: Some(result) };
        assert_eq!(preview_lines(&converted, &EN).1, "Result: 1000×650 · WebP · 85.0 KB (7%)");
        assert_eq!(preview_lines(&converted, &KO).0, "원본: 2000×1300 · PNG · 1.2 MB");
        assert_eq!(preview_lines(&converted, &KO).1, "결과: 1000×650 · WebP · 85.0 KB (7%)");
        // an archive's page has no size on disk to compare with
        let page = Shape { bytes: None, ..source };
        let converted = Preview { image, source: page, result: Some(result) };
        assert_eq!(preview_lines(&converted, &EN).0, "Original: 2000×1300 · PNG");
        assert_eq!(preview_lines(&converted, &EN).1, "Result: 1000×650 · WebP · 85.0 KB");
    }

    #[test]
    fn the_folders_are_read_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        let typed = format!(" \"{}\" ", dir.path().display());
        assert_eq!(folders(&typed, " "), Ok((dir.path().to_path_buf(), None)));
        assert_eq!(folders(&typed, " D:\\out "), Ok((dir.path().to_path_buf(), Some(PathBuf::from("D:\\out")))));
        // a relative output folder is below the source folder, or the archive's folder
        assert_eq!(folders(&typed, "converted"), Ok((dir.path().to_path_buf(), Some(dir.path().join("converted")))));
        let zip = dir.path().join("book.cbz");
        std::fs::write(&zip, b"x").unwrap();
        let typed_zip = zip.display().to_string();
        assert_eq!(folders(&typed_zip, "out"), Ok((zip.clone(), Some(dir.path().join("out")))));
        assert_eq!(folders("", "x"), Err(FormError::NoSource));
        assert!(matches!(folders("Z:\\no\\such\\folder", ""), Err(FormError::SourceMissing(_))));
    }
}
