//! Batch conversion on real files: where outputs go, what is skipped or fails, stopping.

use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use image::{DynamicImage, ImageEncoder, ImageFormat, Rgba, RgbaImage};
use iv_codec::default_registry;
use iv_codec::encode::{EncodeOptions, Encoders};
use iv_core::{CancelToken, Error, FormatId, Source};
use iv_pipeline::batch::{
    BatchEvent, BatchPlan, Failure, ItemOutcome, Preview, PreviewCache, Shape, Summary, preview, preview_with_cache,
    run,
};

fn image(w: u32, h: u32) -> RgbaImage {
    RgbaImage::from_fn(w, h, |x, y| Rgba([(x * 7) as u8, (y * 11) as u8, 100, 255]))
}

fn encode(img: &RgbaImage, format: ImageFormat) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    let d = if format == ImageFormat::Jpeg {
        DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(img.clone()).to_rgb8())
    } else {
        DynamicImage::ImageRgba8(img.clone())
    };
    d.write_to(&mut out, format).unwrap();
    out.into_inner()
}

fn put(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = root.join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, bytes).unwrap();
    p
}

fn plan(input: &Path, out_dir: Option<&Path>, format: FormatId) -> BatchPlan {
    BatchPlan {
        inputs: vec![input.to_path_buf()],
        recursive: true,
        out_dir: out_dir.map(Path::to_path_buf),
        keep_tree: true,
        format,
        options: EncodeOptions::default(),
        ops: Vec::new(),
        max_side: None,
        keep_metadata: true,
        overwrite: false,
        jobs: 3,
    }
}

/// Runs `plan`, returning the summary and every event.
fn go(plan: &BatchPlan, cancel: &CancelToken) -> (Summary, Vec<BatchEvent>) {
    let events = Mutex::new(Vec::new());
    let summary = run(plan, &default_registry(), &Encoders::default(), cancel, &|e| events.lock().unwrap().push(e));
    (summary, events.into_inner().unwrap())
}

/// Every file below `root`, relative to it with `/` separators, sorted.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out.sort();
    out
}

fn size_of(path: &Path) -> (u32, u32) {
    let info = default_registry().probe(&Source::from_path(path)).unwrap();
    (info.width, info.height)
}

#[test]
fn a_folder_tree_is_converted_into_the_same_tree() {
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("in"), dir.path().join("out"));
    let png = encode(&image(40, 20), ImageFormat::Png);
    let jpeg = encode(&image(30, 60), ImageFormat::Jpeg);
    // the same name in two folders: the reason the tree is kept
    put(&src, "001.png", &png);
    put(&src, "ch1/001.png", &png);
    put(&src, "ch2/001.jpg", &jpeg);
    put(&src, "ch2/deep/photo.jpg", &jpeg);
    put(&src, "ch2/readme.txt", b"not an image");

    let (summary, events) = go(&plan(&src, Some(&out), FormatId::Webp), &CancelToken::new());
    assert_eq!((summary.total, summary.converted, summary.skipped, summary.failed), (4, 4, 0, 0), "{events:?}");
    assert_eq!(summary.not_started, 0);
    assert_eq!(tree(&out), ["001.webp", "ch1/001.webp", "ch2/001.webp", "ch2/deep/photo.webp"]);
    // real WebP files of the right size, and the sources untouched
    assert_eq!(size_of(&out.join("ch1/001.webp")), (40, 20));
    assert_eq!(size_of(&out.join("ch2/deep/photo.webp")), (30, 60));
    let id = default_registry().identify(&Source::from_path(out.join("001.webp"))).unwrap();
    assert_eq!(id.format, FormatId::Webp);
    assert_eq!(tree(&src).len(), 5);
    // one Listed with the total, then one event per file, each index once
    let Some(BatchEvent::Listed { files }) = events.first() else { panic!("{events:?}") };
    let listed: Vec<String> = files.iter().map(|f| f.rel.to_string_lossy().replace('\\', "/")).collect();
    assert_eq!(listed, ["001.png", "ch1/001.png", "ch2/001.jpg", "ch2/deep/photo.jpg"]);
    assert_eq!(files[0].len, Some(png.len() as u64));
    let mut indices: Vec<usize> = events
        .iter()
        .filter_map(|e| if let BatchEvent::Item { index, .. } = e { Some(*index) } else { None })
        .collect();
    indices.sort_unstable();
    assert_eq!(indices, [0, 1, 2, 3]);

    // again: everything is there already, so nothing is written (a stopped run goes on like this)
    let before = std::fs::metadata(out.join("001.webp")).unwrap().modified().unwrap();
    let (again, _) = go(&plan(&src, Some(&out), FormatId::Webp), &CancelToken::new());
    assert_eq!((again.converted, again.skipped, again.failed), (0, 4, 0));
    assert_eq!(std::fs::metadata(out.join("001.webp")).unwrap().modified().unwrap(), before);
    // unless replacing is asked for
    let mut replace = plan(&src, Some(&out), FormatId::Webp);
    replace.overwrite = true;
    assert_eq!(go(&replace, &CancelToken::new()).0.converted, 4);
}

#[test]
fn flat_output_reports_the_files_that_would_collide() {
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("in"), dir.path().join("out"));
    let png = encode(&image(8, 8), ImageFormat::Png);
    put(&src, "a/001.png", &png);
    put(&src, "b/001.png", &png);
    put(&src, "b/002.png", &png);
    let mut flat = plan(&src, Some(&out), FormatId::Jpeg);
    flat.keep_tree = false;
    let (summary, events) = go(&flat, &CancelToken::new());
    assert_eq!((summary.total, summary.converted, summary.failed), (3, 2, 1), "{events:?}");
    assert_eq!(tree(&out), ["001.jpg", "002.jpg"]);
    let collided: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BatchEvent::Item { item, outcome: ItemOutcome::Failed(Failure::SameOutput { other }), .. } => {
                Some((item.source.clone(), other.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(collided, [(src.join("b").join("001.png"), src.join("a").join("001.png"))]);
}

#[test]
fn the_output_folder_inside_the_input_is_not_converted_again() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let out = src.join("converted");
    put(&src, "a.png", &encode(&image(8, 8), ImageFormat::Png));
    put(&src, "sub/b.png", &encode(&image(8, 8), ImageFormat::Png));
    for round in 0..2 {
        let (summary, events) = go(&plan(&src, Some(&out), FormatId::Png), &CancelToken::new());
        assert_eq!(summary.total, 2, "round {round}: {events:?}");
        assert_eq!(tree(&out), ["a.png", "sub/b.png"], "round {round}");
    }
}

#[test]
fn a_broken_file_fails_alone_and_large_images_are_scaled_down() {
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("in"), dir.path().join("out"));
    put(&src, "big.png", &encode(&image(200, 100), ImageFormat::Png));
    put(&src, "small.png", &encode(&image(20, 10), ImageFormat::Png));
    put(&src, "tall.jpg", &encode(&image(50, 400), ImageFormat::Jpeg));
    put(&src, "broken.png", b"\x89PNG\r\n\x1a\nnot really a png");
    let mut p = plan(&src, Some(&out), FormatId::Png);
    p.max_side = Some(100);
    let (summary, events) = go(&p, &CancelToken::new());
    assert_eq!((summary.total, summary.converted, summary.failed), (4, 3, 1), "{events:?}");
    assert_eq!(tree(&out), ["big.png", "small.png", "tall.png"], "no half-written file for the broken one");
    assert_eq!(size_of(&out.join("big.png")), (100, 50));
    assert_eq!(size_of(&out.join("small.png")), (20, 10), "never enlarged");
    assert_eq!(size_of(&out.join("tall.png")), (13, 100));
    let failed: Vec<&Path> = events
        .iter()
        .filter_map(|e| match e {
            BatchEvent::Item { item, outcome: ItemOutcome::Failed(Failure::Error(_)), .. } => {
                Some(item.source.as_path())
            }
            _ => None,
        })
        .collect();
    assert_eq!(failed, [src.join("broken.png")]);
}

#[test]
fn without_an_output_folder_files_go_beside_their_sources() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let png = encode(&image(8, 8), ImageFormat::Png);
    put(&src, "a.png", &png);
    put(&src, "sub/b.png", &png);
    put(&src, "sub/c.bmp", &encode(&image(8, 8), ImageFormat::Bmp));
    let (summary, _) = go(&plan(&src, None, FormatId::Bmp), &CancelToken::new());
    // c.bmp is already what it would become: left alone unless replacing is asked for
    assert_eq!((summary.converted, summary.skipped, summary.failed), (2, 1, 0));
    assert_eq!(tree(&src), ["a.bmp", "a.png", "sub/b.bmp", "sub/b.png", "sub/c.bmp"]);
}

/// Beside the sources, a second run finds its own outputs among the files: they are skipped,
/// not failed or re-encoded, and an original already in the target format is never replaced by
/// another file's output, even with replacing asked for.
#[test]
fn beside_the_sources_a_run_goes_on_and_never_replaces_another_original() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let png = encode(&image(8, 8), ImageFormat::Png);
    put(&src, "a.png", &png);
    put(&src, "sub/b.png", &png);
    let (first, events) = go(&plan(&src, None, FormatId::Bmp), &CancelToken::new());
    assert_eq!((first.converted, first.skipped, first.failed), (2, 0, 0), "{events:?}");
    let made = std::fs::metadata(src.join("a.bmp")).unwrap().modified().unwrap();
    for overwrite in [false, true] {
        let mut p = plan(&src, None, FormatId::Bmp);
        p.overwrite = overwrite;
        let (again, events) = go(&p, &CancelToken::new());
        assert_eq!(again.total, 4, "the outputs are listed too: {events:?}");
        assert_eq!((again.converted, again.skipped, again.failed), (0, 4, 0), "overwrite {overwrite}: {events:?}");
        assert_eq!(std::fs::metadata(src.join("a.bmp")).unwrap().modified().unwrap(), made);
    }
    // an original c.bmp beside c.png: neither replaces the other
    let original = encode(&image(5, 3), ImageFormat::Bmp);
    put(&src, "c.png", &png);
    put(&src, "c.bmp", &original);
    let mut p = plan(&src, None, FormatId::Bmp);
    p.overwrite = true;
    let (summary, events) = go(&p, &CancelToken::new());
    assert_eq!(summary.failed, 0, "{events:?}");
    assert_eq!(std::fs::read(src.join("c.bmp")).unwrap(), original);
}

/// An output folder that is the input folder (or holds it) still converts the subfolders.
#[test]
fn the_input_folder_as_the_output_folder_still_walks_its_subfolders() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let png = encode(&image(8, 8), ImageFormat::Png);
    put(&src, "a.png", &png);
    put(&src, "sub/b.png", &png);
    let (summary, events) = go(&plan(&src, Some(&src), FormatId::Bmp), &CancelToken::new());
    assert_eq!((summary.total, summary.converted), (2, 2), "{events:?}");
    assert_eq!(tree(&src), ["a.bmp", "a.png", "sub/b.bmp", "sub/b.png"]);
    // the parent as the output folder, flat
    let mut p = plan(&src, Some(dir.path()), FormatId::Webp);
    p.keep_tree = false;
    let (summary, events) = go(&p, &CancelToken::new());
    assert_eq!(summary.converted, 2, "{events:?}");
    assert!(dir.path().join("b.webp").exists());
}

#[test]
fn archive_pages_need_an_output_folder_and_keep_their_folders_under_the_archive_name() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("book.zip");
    let png = encode(&image(12, 6), ImageFormat::Png);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
    for name in ["ch1/001.png", "ch1/002.png", "ch2/001.png"] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&png).unwrap();
    }
    zip.finish().unwrap();

    let (beside, events) = go(&plan(&archive, None, FormatId::Jpeg), &CancelToken::new());
    assert_eq!((beside.total, beside.converted, beside.failed), (3, 0, 3), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BatchEvent::Item { outcome: ItemOutcome::Failed(Failure::NeedsOutputFolder), .. }))
    );

    let out = dir.path().join("out");
    let (summary, events) = go(&plan(&archive, Some(&out), FormatId::Jpeg), &CancelToken::new());
    assert_eq!((summary.converted, summary.failed), (3, 0), "{events:?}");
    assert_eq!(tree(&out), ["book/ch1/001.jpg", "book/ch1/002.jpg", "book/ch2/001.jpg"]);
    assert_eq!(size_of(&out.join("book/ch2/001.jpg")), (12, 6));
}

#[test]
fn a_cancelled_run_starts_no_more_files_and_can_be_continued() {
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("in"), dir.path().join("out"));
    let png = encode(&image(16, 16), ImageFormat::Png);
    for i in 0..12 {
        put(&src, &format!("{i:02}.png"), &png);
    }
    // cancelled before it starts: the files are counted, none is touched
    let cancel = CancelToken::new();
    cancel.cancel();
    let (summary, _) = go(&plan(&src, Some(&out), FormatId::Jpeg), &cancel);
    assert_eq!((summary.total, summary.converted, summary.not_started), (12, 0, 12));
    assert!(tree(&out).is_empty());

    // cancelled from the third file's report, one file at a time: the rest never start
    let cancel = CancelToken::new();
    let mut one = plan(&src, Some(&out), FormatId::Jpeg);
    one.jobs = 1;
    let seen = Mutex::new(0);
    let summary = run(&one, &default_registry(), &Encoders::default(), &cancel, &|e| {
        if matches!(e, BatchEvent::Item { .. }) {
            let mut n = seen.lock().unwrap();
            *n += 1;
            if *n == 3 {
                cancel.cancel();
            }
        }
    });
    assert_eq!((summary.converted, summary.not_started), (3, 9));
    assert_eq!(tree(&out), ["00.jpg", "01.jpg", "02.jpg"], "whole files only, no temporary ones");

    // started again: the three are skipped, the nine converted
    let (rest, _) = go(&one, &CancelToken::new());
    assert_eq!((rest.converted, rest.skipped, rest.not_started), (9, 3, 0));
    assert_eq!(tree(&out).len(), 12);
}

#[test]
fn an_input_that_cannot_be_listed_is_a_failure_of_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let mut p = plan(&dir.path().join("gone.zip"), Some(&out), FormatId::Png);
    p.inputs.push(put(dir.path(), "ok.png", &encode(&image(4, 4), ImageFormat::Png)));
    let (summary, events) = go(&p, &CancelToken::new());
    assert_eq!((summary.total, summary.converted, summary.failed, summary.not_started), (1, 1, 1, 0), "{events:?}");
    assert!(events.iter().any(|e| matches!(e, BatchEvent::ListFailed { .. })));
}

#[test]
fn a_preview_shows_the_file_or_what_the_conversion_makes_of_it_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let png = encode(&image(400, 200), ImageFormat::Png);
    let file = put(&src, "a.png", &png);
    let (reg, enc) = (default_registry(), Encoders::default());

    // as it is: fitted into the asked side, never enlarged
    let p = preview(&reg, &enc, &file, None, 100, &CancelToken::new()).unwrap();
    assert_eq!((p.image.width(), p.image.height()), (100, 50));
    assert_eq!((p.source.width, p.source.height, p.source.format), (400, 200, FormatId::Png));
    assert_eq!(p.source.bytes, Some(png.len() as u64));
    assert!(p.result.is_none());
    let small = preview(&reg, &enc, &file, None, 4000, &CancelToken::new()).unwrap();
    assert_eq!((small.image.width(), small.image.height()), (400, 200));

    // as the plan converts it: the result's format, size after scaling and byte count
    let out = dir.path().join("out");
    let mut plan = plan(&src, Some(&out), FormatId::Jpeg);
    plan.max_side = Some(200);
    let p = preview(&reg, &enc, &file, Some(&plan), 100, &CancelToken::new()).unwrap();
    let result = p.result.expect("a converted preview says what the result is");
    assert_eq!((result.width, result.height, result.format), (200, 100, FormatId::Jpeg));
    assert_eq!((p.image.width(), p.image.height()), (100, 50));
    assert_eq!((p.source.width, p.source.height), (400, 200), "the source is still described");
    // the byte count is what the conversion really writes
    assert_eq!(go(&plan, &CancelToken::new()).0.converted, 1);
    assert_eq!(result.bytes, Some(std::fs::metadata(out.join("a.jpg")).unwrap().len()));

    // previewing wrote nothing, and a cancelled or unreadable one is an error
    let other = dir.path().join("untouched");
    let plan = BatchPlan { out_dir: Some(other.clone()), ..plan };
    preview(&reg, &enc, &file, Some(&plan), 100, &CancelToken::new()).unwrap();
    assert!(!other.exists());
    assert_eq!(tree(&src), ["a.png"]);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(preview(&reg, &enc, &file, Some(&plan), 100, &cancelled).is_err());
    let broken = put(&src, "broken.png", b"\x89PNG\r\n\x1a\nnot really a png");
    assert!(preview(&reg, &enc, &broken, None, 100, &CancelToken::new()).is_err());
}

fn assert_preview_matches(preview: &Preview, image: &iv_core::ImageBuf, source: Shape, result: Option<Shape>) {
    assert_eq!(preview.image.width(), image.width());
    assert_eq!(preview.image.height(), image.height());
    assert_eq!(preview.image.format(), image.format());
    assert_eq!(preview.image.data(), image.data(), "preview pixels must be exactly the decoded output");
    assert_eq!(preview.source, source);
    assert_eq!(preview.result, result);
}

/// The preview a fresh conversion would show: the encoded bytes decoded and thumbnailed the
/// long way. The optimized preview must match it pixel for pixel.
fn reference_preview(file: &Path, plan: &BatchPlan, side: u32) -> (iv_core::ImageBuf, Shape, Shape) {
    let (reg, enc) = (default_registry(), Encoders::default());
    let src = Source::from_path(file);
    let info = reg.probe(&src).unwrap();
    let (width, height) = info.display_size();
    let source = Shape { width, height, format: info.format, bytes: src.len().ok() };
    let req = iv_pipeline::export::ExportRequest {
        source: file.to_path_buf(),
        ops: plan.ops.clone(),
        format: plan.format,
        options: plan.options.clone(),
        dest: PathBuf::new(),
        background: [255, 255, 255],
        keep_metadata: plan.keep_metadata,
    };
    let (bytes, _) = iv_pipeline::export::encode(&reg, &enc, &req).unwrap();
    let len = bytes.len() as u64;
    let made = Source::from_bytes(format!("preview.{}", plan.format.canonical_extension()), bytes);
    let info = reg.probe(&made).unwrap();
    let (width, height) = info.display_size();
    let image = iv_pipeline::thumbnail::thumbnail(&reg, &made, side, &CancelToken::new()).unwrap();
    (image, source, Shape { width, height, format: plan.format, bytes: Some(len) })
}

#[test]
fn previews_match_the_uncached_reference_for_lossless_and_lossy_targets() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let (reg, enc) = (default_registry(), Encoders::default());
    let jpeg_enc = Encoders::default();
    let options = |format: FormatId, pairs: &[&str]| {
        let pairs: Vec<String> = pairs.iter().map(|p| p.to_string()).collect();
        EncodeOptions::parse(jpeg_enc.for_format(format).unwrap().options(), &pairs).unwrap()
    };
    let webp_options = |pairs: &[&str]| options(FormatId::Webp, pairs);

    // an alpha picture, a tagged JPEG (EXIF rotation) and a Display P3 PNG (ICC profile)
    let alpha =
        RgbaImage::from_fn(28, 20, |x, y| Rgba([(x * 9) as u8, (y * 12) as u8, 80, if x < 14 { 0 } else { 255 }]));
    let png_file = put(&src, "alpha.png", &encode(&alpha, ImageFormat::Png));
    let jpeg = encode(&image(30, 22), ImageFormat::Jpeg);
    let tagged_jpeg = iv_codec::exif_edit::jpeg_with_orientation(&jpeg, 6).unwrap();
    let jpeg_file = put(&src, "tagged.jpg", &tagged_jpeg);
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let mut wide_png = Vec::new();
    {
        let mut pe = image::codecs::png::PngEncoder::new(&mut wide_png);
        pe.set_icc_profile(p3).unwrap();
        pe.write_image(alpha.as_raw(), 28, 20, image::ExtendedColorType::Rgba8).unwrap();
    }
    let wide_file = put(&src, "wide.png", &wide_png);

    let targets: Vec<(FormatId, EncodeOptions)> = vec![
        (FormatId::Png, EncodeOptions::default()),
        (FormatId::Bmp, EncodeOptions::default()),
        (FormatId::Qoi, EncodeOptions::default()),
        (FormatId::Tiff, EncodeOptions::default()),
        (FormatId::Webp, EncodeOptions::default()),
        (FormatId::Webp, webp_options(&["lossless=true"])),
        (FormatId::Jxl, options(FormatId::Jxl, &["lossless=true"])),
        (FormatId::Jpeg, EncodeOptions::default()),
    ];
    for file in [&png_file, &jpeg_file, &wide_file] {
        for (format, options) in &targets {
            for keep_metadata in [true, false] {
                let mut p = plan(&src, None, *format);
                p.options = options.clone();
                p.keep_metadata = keep_metadata;
                let p = BatchPlan { ops: vec![iv_ops::Op::rotate_cw()], ..p };
                let cache = PreviewCache::new();
                let got = preview_with_cache(&cache, &reg, &enc, file, Some(&p), 64, &CancelToken::new()).unwrap();
                let (image, source, result) = reference_preview(file, &p, 64);
                assert_eq!(
                    got.result.as_ref().unwrap().bytes,
                    result.bytes,
                    "byte count is the real one for {format:?} {file:?}"
                );
                assert_preview_matches(&got, &image, source, Some(result));
            }
        }
    }
}

#[test]
fn preview_cache_hits_on_revisit_and_toggle_and_invalidates_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let file = put(&src, "a.png", &encode(&image(60, 40), ImageFormat::Png));
    let (reg, enc) = (default_registry(), Encoders::default());
    let cache = PreviewCache::new();
    let mut plan = plan(&src, None, FormatId::Webp);
    plan.max_side = Some(30);
    let side = 64;
    let call = |plan: Option<&BatchPlan>, side: u32| {
        preview_with_cache(&cache, &reg, &enc, &file, plan, side, &CancelToken::new())
    };

    let first = call(Some(&plan), side).unwrap();
    let s = cache.stats();
    assert_eq!((s.entries, s.hits, s.misses), (1, 0, 1));
    let again = call(Some(&plan), side).unwrap();
    assert_eq!(again.image.data(), first.image.data());
    assert_eq!(again.result, first.result);
    assert_eq!(cache.stats().hits, 1, "revisiting the same row hits the cache");

    // toggling "show result" off and on hits both cached previews
    let off = call(None, side).unwrap();
    assert!(off.result.is_none());
    call(None, side).unwrap();
    call(Some(&plan), side).unwrap();
    let s = cache.stats();
    assert_eq!((s.entries, s.hits, s.misses), (2, 3, 2));

    // a different quality, format, max_side, metadata flag, op or side is a new key
    let base_misses = cache.stats().misses;
    let mut changed = plan.clone();
    changed.options =
        EncodeOptions::parse(enc.for_format(FormatId::Webp).unwrap().options(), &["quality=40".into()]).unwrap();
    call(Some(&changed), side).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 1, "quality changed");
    let mut changed = plan.clone();
    changed.format = FormatId::Jpeg;
    call(Some(&changed), side).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 2, "format changed");
    let mut changed = plan.clone();
    changed.max_side = Some(20);
    call(Some(&changed), side).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 3, "max_side changed");
    let mut changed = plan.clone();
    changed.keep_metadata = false;
    call(Some(&changed), side).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 4, "metadata flag changed");
    let mut changed = plan.clone();
    changed.ops.push(iv_ops::Op::rotate_cw());
    call(Some(&changed), side).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 5, "ops changed");
    call(Some(&plan), side + 1).unwrap();
    assert_eq!(cache.stats().misses, base_misses + 6, "side changed");

    // the file on disk changed: the stamp no longer matches, so it is made anew
    let edited = encode(&image(60, 30), ImageFormat::Png);
    std::fs::write(&file, &edited).unwrap();
    let after_edit = call(Some(&plan), side).unwrap();
    assert_eq!(after_edit.source.bytes, Some(edited.len() as u64));
    assert_eq!((after_edit.source.width, after_edit.source.height), (60, 30));
    assert_eq!(cache.stats().misses, base_misses + 7, "file edit invalidates");

    // a corrupt file is not cached: both calls fail and the cache keeps its entries
    let broken = put(&src, "broken.png", b"\x89PNG\r\n\x1a\nnot really a png");
    let entries_before = cache.stats().entries;
    let misses_before = cache.stats().misses;
    assert!(preview_with_cache(&cache, &reg, &enc, &broken, Some(&plan), side, &CancelToken::new()).is_err());
    assert!(preview_with_cache(&cache, &reg, &enc, &broken, Some(&plan), side, &CancelToken::new()).is_err());
    assert_eq!(cache.stats().entries, entries_before);
    assert_eq!(cache.stats().misses, misses_before + 2);
}

#[test]
fn preview_cache_stays_bounded_and_a_cancelled_preview_is_never_cached() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let (reg, enc) = (default_registry(), Encoders::default());
    let cache = PreviewCache::new();
    let png = encode(&image(16, 16), ImageFormat::Png);
    let mut files = Vec::new();
    for i in 0..10 {
        files.push(put(&src, &format!("{i:02}.png"), &png));
    }
    for file in &files {
        preview_with_cache(&cache, &reg, &enc, file, None, 16, &CancelToken::new()).unwrap();
    }
    let s = cache.stats();
    assert_eq!(s.entries, 8, "never more than eight entries");
    assert!(s.bytes <= 32 * 1024 * 1024);
    let misses = s.misses;
    preview_with_cache(&cache, &reg, &enc, &files[0], None, 16, &CancelToken::new()).unwrap();
    assert_eq!(cache.stats().misses, misses + 1, "the oldest file was evicted");
    assert_eq!(cache.stats().entries, 8);

    // cancelled before start: an error, and the cache is not touched (neither hit nor store)
    let before = cache.stats();
    let cancelled = CancelToken::new();
    cancelled.cancel();
    for plan in [None, Some(&plan(&src, None, FormatId::Webp))] {
        let err = preview_with_cache(&cache, &reg, &enc, &files[0], plan, 16, &cancelled).unwrap_err();
        assert!(matches!(err, Error::Cancelled), "{err:?}");
    }
    assert_eq!(cache.stats(), before);
}
