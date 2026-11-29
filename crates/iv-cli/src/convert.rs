//! `iv convert` and `iv fix-ext`: format conversion with optional edits, and extension repair.

use std::path::PathBuf;
use std::process::ExitCode;

use iv_codec::default_registry;
use iv_codec::encode::{EncodeOptions, Encoders};
use iv_core::{CancelToken, FormatId, Orientation, Source};
use iv_ops::Op;
use iv_pipeline::batch::{BatchEvent, BatchPlan, Failure, ItemOutcome, run};
use iv_pipeline::export::{ExportOutcome, fix_extension, with_extension};

use crate::files;

pub const CONVERT_USAGE: &str = "iv convert --to <format> [--out <dir>] [--tree] [--opt key=value]... \
[--rotate cw|ccw|180] [--flip h|v] [--max <pixels>] [--no-metadata] [--overwrite] [--jobs <n>] <file|dir>...";

struct ConvertArgs {
    format: FormatId,
    out_dir: Option<PathBuf>,
    /// Keep each file's path below its input folder under `--out`.
    tree: bool,
    options: Vec<String>,
    ops: Vec<Op>,
    max_side: Option<u32>,
    keep_metadata: bool,
    overwrite: bool,
    /// Files converted at once; 0: one per processor.
    jobs: usize,
    inputs: Vec<String>,
}

fn positive(name: &str, v: &str) -> Result<u32, String> {
    v.parse().ok().filter(|n| *n > 0).ok_or_else(|| format!("{name}: '{v}' is not a positive number"))
}

fn parse(args: &[String]) -> Result<ConvertArgs, String> {
    let mut a = ConvertArgs {
        format: FormatId::Png,
        out_dir: None,
        tree: false,
        options: Vec::new(),
        ops: Vec::new(),
        max_side: None,
        keep_metadata: true,
        overwrite: false,
        jobs: 0,
        inputs: Vec::new(),
    };
    let mut format = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--to" => {
                let v = value("--to")?;
                format = Some(FormatId::from_extension(&v).ok_or_else(|| format!("unknown format '{v}'"))?);
            }
            "--out" => a.out_dir = Some(PathBuf::from(value("--out")?)),
            "--tree" => a.tree = true,
            "--opt" => a.options.push(value("--opt")?),
            "--rotate" => a.ops.push(match value("--rotate")?.as_str() {
                "cw" | "90" => Op::rotate_cw(),
                "ccw" | "270" | "-90" => Op::rotate_ccw(),
                "180" => Op::Orient(Orientation::Rotate180),
                other => return Err(format!("--rotate: '{other}' is not cw, ccw or 180")),
            }),
            "--flip" => a.ops.push(match value("--flip")?.as_str() {
                "h" => Op::flip_h(),
                "v" => Op::flip_v(),
                other => return Err(format!("--flip: '{other}' is not h or v")),
            }),
            "--max" => a.max_side = Some(positive("--max", &value("--max")?)?),
            "--jobs" => a.jobs = positive("--jobs", &value("--jobs")?)? as usize,
            "--no-metadata" => a.keep_metadata = false,
            "--overwrite" => a.overwrite = true,
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            input => a.inputs.push(input.to_string()),
        }
    }
    a.format = format.ok_or("--to is required")?;
    if a.inputs.is_empty() {
        return Err("no input files".into());
    }
    if a.tree && a.out_dir.is_none() {
        return Err("--tree needs --out".into());
    }
    Ok(a)
}

/// One line for a finished file, or for an input that could not be listed.
fn report(event: BatchEvent, overwrite: bool) {
    let (item, outcome, elapsed) = match event {
        BatchEvent::Item { item, outcome, elapsed, .. } => (item, outcome, elapsed),
        BatchEvent::ListFailed { path, error } => return println!("FAIL  {}: {error}", path.display()),
        BatchEvent::Listed { .. } => return,
    };
    let (src, dest) = (item.source.display(), item.dest.display());
    let ms = elapsed.as_secs_f64() * 1000.0;
    match outcome {
        // with --overwrite only a file the run must not touch is skipped (batch::settled)
        ItemOutcome::Skipped if overwrite && item.source == item.dest => {
            println!("skip  {src} (another file of this run converts to it: left as it is)")
        }
        ItemOutcome::Skipped if overwrite => {
            println!("skip  {src} ({dest} is another file of this run: left as it is)")
        }
        ItemOutcome::Skipped => println!("skip  {dest} (exists; --overwrite to replace)"),
        // two inputs for one output (photo.jpg and photo.png -> photo.webp): only the first is
        // converted, so the other is never silently lost or mixed into it
        ItemOutcome::Failed(Failure::SameOutput { other }) => {
            println!("FAIL  {src}: same output {dest} as {}", other.display())
        }
        ItemOutcome::Failed(e) => println!("FAIL  {src}: {e}"),
        ItemOutcome::Converted(ExportOutcome::LosslessOrientation) => {
            println!("ok    {src} -> {dest} (lossless EXIF rotation, {ms:.0} ms)")
        }
        ItemOutcome::Converted(ExportOutcome::JpegRecompressed { bytes }) => {
            println!("ok    {src} -> {dest} (lossless JPEG recompression, {} KiB, {ms:.0} ms)", bytes / 1024)
        }
        ItemOutcome::Converted(ExportOutcome::JpegRebuilt { bytes }) => println!(
            "ok    {src} -> {dest} (JPEG rebuilt from its JPEG XL reconstruction data, {} KiB, {ms:.0} ms)",
            bytes / 1024
        ),
        ItemOutcome::Converted(ExportOutcome::Encoded { bytes, dropped_frames }) => {
            let note = if dropped_frames > 0 {
                format!(", first frame only: {dropped_frames} frames not saved")
            } else {
                String::new()
            };
            println!("ok    {src} -> {dest} ({} KiB, {ms:.0} ms{note})", bytes / 1024);
        }
    }
}

pub fn convert(args: &[String]) -> ExitCode {
    let a = match parse(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}\nusage: {CONVERT_USAGE}");
            return ExitCode::from(2);
        }
    };
    let encoders = Encoders::default();
    let Some(encoder) = encoders.for_format(a.format) else {
        let known: Vec<_> = encoders.all().map(|e| e.info().format.canonical_extension()).collect();
        eprintln!("cannot write {} (writable: {})", a.format, known.join(", "));
        return ExitCode::from(2);
    };
    let options = match EncodeOptions::parse(encoder.options(), &a.options) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if let Some(dir) = &a.out_dir
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        eprintln!("{}: {e}", dir.display());
        return ExitCode::FAILURE;
    }
    let plan = BatchPlan {
        inputs: a.inputs.iter().map(PathBuf::from).collect(),
        recursive: true,
        out_dir: a.out_dir,
        keep_tree: a.tree,
        format: a.format,
        options,
        ops: a.ops,
        max_side: a.max_side,
        keep_metadata: a.keep_metadata,
        overwrite: a.overwrite,
        jobs: a.jobs,
    };
    let summary = run(&plan, &default_registry(), &encoders, &CancelToken::never(), &|e| report(e, plan.overwrite));
    println!("{} file(s), {} failed, {:.1} s", summary.total, summary.failed, summary.elapsed.as_secs_f64());
    if summary.failed > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

pub fn fix_ext(args: &[String]) -> ExitCode {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let inputs: Vec<String> = args.iter().filter(|a| *a != "--dry-run").cloned().collect();
    if inputs.is_empty() {
        eprintln!("usage: iv fix-ext [--dry-run] <file|dir>...");
        return ExitCode::from(2);
    }
    let reg = default_registry();
    let mut failed = 0;
    for path in files::collect(&inputs) {
        if dry_run {
            match reg.identify(&Source::from_path(&path)) {
                Ok(id) if id.extension_mismatch() => {
                    println!("would rename {} -> {}", path.display(), with_extension(&path, id.format).display())
                }
                Ok(_) => {}
                Err(e) => println!("FAIL  {}: {e}", path.display()),
            }
            continue;
        }
        match fix_extension(&reg, &path) {
            Ok(Some(new)) => println!("renamed {} -> {}", path.display(), new.display()),
            Ok(None) => {}
            Err(e) => {
                failed += 1;
                println!("FAIL  {}: {e}", path.display());
            }
        }
    }
    if failed > 0 { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options_are_read_and_checked() {
        let a = parse(&args(&["--to", "webp", "--out", "o", "--tree", "--jobs", "3", "--max", "1920", "in"])).unwrap();
        assert_eq!((a.format, a.tree, a.jobs, a.max_side), (FormatId::Webp, true, 3, Some(1920)));
        assert_eq!((a.out_dir, a.inputs), (Some(PathBuf::from("o")), vec!["in".to_string()]));
        // as before: flat output, every processor
        let a = parse(&args(&["--to", "png", "--out", "o", "in"])).unwrap();
        assert_eq!((a.tree, a.jobs, a.overwrite, a.keep_metadata), (false, 0, false, true));
        for bad in [
            &["--to", "png"][..],
            &["in"],
            &["--to", "png", "--tree", "in"],
            &["--to", "png", "--jobs", "0", "in"],
            &["--to", "png", "--max", "x", "in"],
            &["--to", "nope", "in"],
            &["--to", "png", "--what", "in"],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
