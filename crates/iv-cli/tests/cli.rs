//! End-to-end tests of the `iv` CLI executable (`--version`, `formats`, `probe`, `convert`,
//! `fix-ext`, and usage/error exit codes).

use std::path::Path;
use std::process::{Command, Output};

use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};

const IV: &str = env!("CARGO_BIN_EXE_iv");

fn iv(args: &[&str]) -> Output {
    Command::new(IV).args(args).output().expect("spawn iv")
}

fn write_png(path: &Path, w: u32, h: u32) {
    let img = RgbaImage::from_fn(w, h, |x, y| Rgba([(x * 16) as u8, (y * 16) as u8, 128, 255]));
    DynamicImage::ImageRgba8(img).save_with_format(path, ImageFormat::Png).unwrap();
}

#[test]
fn version_and_formats_succeed() {
    let out = iv(&["--version"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim(), format!("iv {}", env!("CARGO_PKG_VERSION")));

    let out = iv(&["formats"]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("JPEG") && stdout.contains("PNG") && stdout.contains("JPEG XL"), "{stdout}");
}

#[test]
fn missing_or_unknown_command_exits_with_usage_code() {
    for args in [&[][..], &["nope"][..], &["probe"][..]] {
        let out = iv(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("usage:"), "{args:?}: {stderr}");
    }
}

#[test]
fn probe_reports_dimensions_mismatched_extension_and_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    let ok_png = dir.path().join("sample.png");
    let misnamed = dir.path().join("actually_png.jpg");
    write_png(&ok_png, 12, 8);
    write_png(&misnamed, 6, 4);

    let out = iv(&["probe", ok_png.to_str().unwrap(), misnamed.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("12x8") && stdout.contains("PNG"), "{stdout}");
    assert!(stdout.contains("extension says JPEG, content is PNG"), "{stdout}");

    let missing = dir.path().join("does-not-exist.png");
    let out = iv(&["probe", missing.to_str().unwrap()]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ERROR"), "{stdout}");
}

#[test]
fn convert_writes_resized_output_and_rejects_bad_flags() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("big.png");
    let out_dir = dir.path().join("out");
    write_png(&src, 32, 16);

    let out = iv(&["convert", "--to", "webp", "--max", "8", "--out", out_dir.to_str().unwrap(), src.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    let dest = out_dir.join("big.webp");
    assert!(dest.exists(), "converted file should exist");
    let decoded = image::open(&dest).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (8, 4));

    // --tree requires --out, and --to is mandatory
    for bad in
        [&["convert", src.to_str().unwrap()][..], &["convert", "--to", "png", "--tree", src.to_str().unwrap()][..]]
    {
        let out = iv(bad);
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {out:?}");
    }
}

#[test]
fn fix_ext_dry_run_preserves_name_and_real_run_renames() {
    let dir = tempfile::tempdir().unwrap();
    let misnamed = dir.path().join("photo.jpg");
    let fixed = dir.path().join("photo.png");
    write_png(&misnamed, 10, 10);

    let dry = iv(&["fix-ext", "--dry-run", misnamed.to_str().unwrap()]);
    assert!(dry.status.success(), "{dry:?}");
    assert!(misnamed.exists() && !fixed.exists(), "--dry-run must not rename");

    let real = iv(&["fix-ext", misnamed.to_str().unwrap()]);
    assert!(real.status.success(), "{real:?}");
    assert!(!misnamed.exists() && fixed.exists(), "fix-ext must rename .jpg -> .png");
}
