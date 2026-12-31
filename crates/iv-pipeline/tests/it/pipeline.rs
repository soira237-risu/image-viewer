//! The decoding service against real files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iv_core::{CancelToken, FormatId, ImageInfo, Source};
use iv_pipeline::{Pipeline, PipelineConfig, PipelineEvent};

const SIDE: u32 = 64;
const IMAGE_BYTES: u64 = (SIDE * SIDE * 4) as u64;

fn write_pngs(dir: &Path, n: usize) -> Vec<PathBuf> {
    (0..n)
        .map(|i| {
            let p = dir.join(format!("img{i}.png"));
            image::RgbaImage::from_pixel(SIDE, SIDE, image::Rgba([i as u8, 0, 0, 255])).save(&p).unwrap();
            p
        })
        .collect()
}

fn pipeline(budget: u64, workers: usize) -> (Pipeline, Receiver<PipelineEvent>) {
    let (tx, rx) = channel();
    let tx = std::sync::Mutex::new(tx);
    let p = Pipeline::new(
        Arc::new(iv_codec::default_registry()),
        PipelineConfig { prefetch_workers: workers, budget_bytes: budget, hold_prefetch: None },
        move |e| {
            let _ = tx.lock().unwrap().send(e);
        },
    );
    (p, rx)
}

/// Waits until the pipeline has nothing queued or running.
fn settle(p: &Pipeline) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let s = p.stats();
        if s.queued == 0 && s.in_flight == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("pipeline did not settle: {:?}", p.stats());
}

fn ready_for(rx: &Receiver<PipelineEvent>, path: &Path) -> Arc<iv_codec::Decoded> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left).expect("event before timeout") {
            PipelineEvent::Ready { path: p, decoded, .. } if p == path => return decoded,
            PipelineEvent::Failed { path: p, error, .. } if p == path => panic!("{error}"),
            _ => {}
        }
    }
}

#[test]
fn foreground_load_reports_probe_then_ready_and_then_hits_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let (p, rx) = pipeline(u64::MAX, 1);

    assert!(p.request(&files[0], &[]).is_none(), "cold cache");
    let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(first, PipelineEvent::Probed { ref path, .. } if *path == files[0]), "{first:?}");
    let d = ready_for(&rx, &files[0]);
    assert_eq!(d.image.width(), SIDE);

    let hit = p.request(&files[0], &[]).expect("cache hit");
    assert!(Arc::ptr_eq(&hit, &d), "same decoded image, no re-decode");
}

/// `testdata/jxl/float-hdr.jxl` (4×2 float, linear light up to 12): kept as 8-bit pixels for an
/// SDR screen, with the highlights tone-mapped instead of clipped and their gains kept for an HDR
/// screen.
#[test]
fn float_images_are_kept_tone_mapped_with_their_hdr_gain() {
    let path = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../testdata/jxl/float-hdr.jxl"));
    let (p, rx) = pipeline(u64::MAX, 1);
    assert!(p.request(&path, &[]).is_none());
    let d = ready_for(&rx, &path);
    assert_eq!(d.image.format(), iv_core::PixelFormat::Rgba8);
    let gain = d.hdr.as_ref().expect("highlights above SDR white leave a gain");
    assert_eq!((gain.width(), gain.height()), (4, 2));
    assert!(gain.peak() >= 12.0 && gain.peak() < 14.0, "{}", gain.peak());
    assert_eq!(d.memory_size(), 4 * 2 * 4 + 4 * 2 * 2);

    // what the decoder gave, in linear light, is the 8-bit pixel's light times its gain
    let float =
        iv_codec::default_registry().decode_unmanaged(&Source::from_path(&path), &CancelToken::never()).unwrap();
    let src: &[f32] = bytemuck::cast_slice(float.image.data());
    let lin = |v: u8| iv_core::srgb_decode(v as f32 / 255.0);
    for (i, (s, o)) in src.as_chunks::<4>().0.iter().zip(d.image.data().as_chunks::<4>().0).enumerate() {
        let g = iv_core::HdrGain::decode(gain.data()[i]);
        for c in 0..3 {
            let back = lin(o[c]) * g;
            // 8-bit steps: within half a step of the 8-bit value, scaled by the gain
            let tolerance = 0.01 * g + s[c].max(0.0) * 0.02;
            assert!((back - s[c].max(0.0)).abs() <= tolerance, "pixel {i} channel {c}: {back} vs {}", s[c]);
        }
    }
}

#[path = "../../../iv-codec/tests/it/support/gain_map.rs"]
mod gain_map;

/// An Ultra HDR JPEG is already the 8-bit SDR picture: the pipeline keeps it as decoded (no tone
/// mapping) and passes the decoder's gain map on for an HDR screen.
#[test]
fn an_ultra_hdr_jpeg_keeps_its_pixels_and_its_gain_map() {
    let (w, h) = (32u32, 16u32);
    let base: Vec<u8> = (0..h).flat_map(|_| (0..w).flat_map(|x| [if x < w / 2 { 90 } else { 235 }; 3])).collect();
    let map: Vec<u8> = (0..h / 2).flat_map(|_| (0..w / 2).map(|x| if x < w / 4 { 0 } else { 255 })).collect();
    let base = gain_map::jpeg(&base, w, h, false);
    let map = gain_map::jpeg(&map, w / 2, h / 2, true);
    let map = gain_map::with_segments(&map, &[gain_map::gain_map_xmp(0.0, 2.0, 0.0, false)]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ultrahdr.jpg");
    std::fs::write(&path, gain_map::ultra_hdr(&base, &map, true)).unwrap();

    let (p, rx) = pipeline(u64::MAX, 1);
    assert!(p.request(&path, &[]).is_none());
    let d = ready_for(&rx, &path);
    assert_eq!(d.image.format(), iv_core::PixelFormat::Rgba8);
    let plain =
        iv_codec::default_registry().decode(&Source::from_bytes("sdr.jpg", base), &CancelToken::never()).unwrap();
    assert_eq!(d.image.data(), plain.image.data(), "the SDR picture as the camera made it");
    let gain = d.hdr.as_ref().expect("the gain map reaches the viewer");
    assert_eq!((gain.width(), gain.height()), (w, h));
    let at = |x: u32, y: u32| iv_core::HdrGain::decode(gain.data()[(y * w + x) as usize]);
    assert!((at(2, 3) - 1.0).abs() < 0.01, "{}", at(2, 3));
    assert!((at(30, 12) / 4.0 - 1.0).abs() < 0.03, "{}", at(30, 12));
    assert!(gain.peak() > 3.0, "{}", gain.peak());
    assert_eq!(d.memory_size(), (w * h * 4 + w * h * 2) as usize);
}

/// A 16-bit PQ PNG (`cICP`) is a float image to the pipeline: tone-mapped to 8 bits with its
/// highlights' gains kept.
#[test]
fn a_pq_png_is_tone_mapped_with_its_hdr_gain() {
    let pq = |light: f64| (iv_codec::cicp::pq_inverse_eotf(light) * 65535.0).round() as u16;
    let (white, bright) = (pq(1.0), pq(8.0));
    let px: Vec<u16> = (0..16).flat_map(|i| if i < 8 { [white, white, white, 65535] } else { [bright; 4] }).collect();
    let mut png = Vec::new();
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut png),
        &px.iter().flat_map(|v| v.to_ne_bytes()).collect::<Vec<_>>(),
        4,
        4,
        image::ExtendedColorType::Rgba16,
    )
    .unwrap();
    // cICP (BT.2020, PQ, RGB, full range) right after IHDR
    let mut chunk = 4u32.to_be_bytes().to_vec();
    chunk.extend_from_slice(b"cICP\x09\x10\x00\x01");
    chunk.extend_from_slice(&crc32(&chunk[4..]).to_be_bytes());
    png.splice(33..33, chunk);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pq.png");
    std::fs::write(&path, png).unwrap();

    let (p, rx) = pipeline(u64::MAX, 1);
    assert!(p.request(&path, &[]).is_none());
    let d = ready_for(&rx, &path);
    assert_eq!(d.image.format(), iv_core::PixelFormat::Rgba8);
    assert_eq!(d.info.bits_per_channel, 32);
    let gain = d.hdr.as_ref().expect("highlights above SDR white leave a gain");
    assert!(gain.peak() >= 8.0 && gain.peak() < 9.0, "{}", gain.peak());
    let lin = |v: u8| iv_core::srgb_decode(v as f32 / 255.0);
    // the 8-bit pixel's light times its gain is the light the file holds
    for (i, want) in [(0, 1.0), (12, 8.0)] {
        let back = lin(d.image.data()[i * 4]) * iv_core::HdrGain::decode(gain.data()[i]);
        assert!((back / want - 1.0).abs() < 0.03, "pixel {i}: {back}");
    }
}

#[test]
fn neighbours_are_prefetched_and_then_served_instantly() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 5);
    let (p, rx) = pipeline(u64::MAX, 2);

    p.request(&files[0], &files[1..4]);
    ready_for(&rx, &files[0]);
    settle(&p);
    for f in &files[1..4] {
        assert!(p.cached(f).is_some(), "{} prefetched", f.display());
    }
    assert!(p.cached(&files[4]).is_none(), "not in the plan");
    assert!(p.request(&files[2], &[]).is_some(), "navigating to a prefetched image is a hit");
}

#[test]
fn cache_never_exceeds_the_budget_but_keeps_the_current_image() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 8);
    // room for two and a half images
    let budget = IMAGE_BYTES * 5 / 2;
    let (p, rx) = pipeline(budget, 3);

    for i in 0..files.len() {
        let rest: Vec<PathBuf> = files.iter().skip(i + 1).cloned().collect();
        p.request(&files[i], &rest);
        if p.cached(&files[i]).is_none() {
            ready_for(&rx, &files[i]);
        }
        settle(&p);
        let s = p.stats();
        assert!(s.used_bytes <= budget, "step {i}: {s:?}");
        assert!(p.cached(&files[i]).is_some(), "step {i}: current image is kept");
    }

    // a single image larger than the whole budget is still kept while it is current
    let (tiny, rx) = pipeline(IMAGE_BYTES / 2, 1);
    tiny.request(&files[0], &[]);
    ready_for(&rx, &files[0]);
    assert!(tiny.cached(&files[0]).is_some());
}

#[test]
fn moving_on_drops_work_for_images_that_left_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 40);
    let (p, rx) = pipeline(u64::MAX, 1);

    // queue lots of prefetch work, then immediately jump elsewhere with no neighbours
    p.request(&files[0], &files[1..39]);
    let before: Vec<PathBuf> = p.cached_paths();
    p.request(&files[39], &[]);
    ready_for(&rx, &files[39]);
    settle(&p);

    let after = p.cached_paths();
    let unexpected: Vec<_> = after.iter().filter(|f| **f != files[39] && !before.contains(f)).collect();
    // at most the jobs that were already running when the plan changed can have finished
    assert!(unexpected.len() <= 2, "stale prefetches kept: {unexpected:?}");
    assert!(after.len() < 10, "the 38-image prefetch queue was dropped, cached {}", after.len());
}

#[test]
fn failures_are_reported_and_retried_on_explicit_request() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("broken.png");
    std::fs::write(&bad, b"\x89PNG\r\n\x1a\nnot really").unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);

    for attempt in 0..2 {
        p.request(&bad, &[]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
                PipelineEvent::Failed { path, .. } if path == bad => break,
                PipelineEvent::Ready { .. } => panic!("attempt {attempt}: corrupt file decoded"),
                _ => {}
            }
        }
        settle(&p);
    }
}

#[test]
fn dropping_the_pipeline_stops_its_workers() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 30);
    let (p, _rx) = pipeline(u64::MAX, 3);
    p.request(&files[0], &files[1..]);
    let t = Instant::now();
    drop(p);
    assert!(t.elapsed() < Duration::from_secs(2), "drop took {:?}", t.elapsed());
}

/// A noisy image large enough that decoding takes a while (tens of milliseconds).
fn write_slow_png(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    let mut seed = 0x2545_f491_u32;
    image::RgbImage::from_fn(2500, 2500, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        image::Rgb([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8])
    })
    .save(&p)
    .unwrap();
    p
}

fn wait_until_running(p: &Pipeline) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.stats().in_flight == 0 {
        assert!(Instant::now() < deadline, "decode never started");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The path of the next image announced as decoded.
fn next_ready(rx: &Receiver<PipelineEvent>) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left).expect("event before timeout") {
            PipelineEvent::Ready { path, .. } => return path,
            PipelineEvent::Failed { path, error, .. } => panic!("{}: {error}", path.display()),
            _ => {}
        }
    }
}

fn readies(rx: &Receiver<PipelineEvent>) -> Vec<PathBuf> {
    rx.try_iter()
        .filter_map(|e| match e {
            PipelineEvent::Ready { path, .. } => Some(path),
            _ => None,
        })
        .collect()
}

#[test]
fn quick_browsing_finishes_and_announces_the_image_being_decoded() {
    let dir = tempfile::tempdir().unwrap();
    let slow = write_slow_png(dir.path(), "a-slow.png");
    let files = write_pngs(dir.path(), 3);
    let (p, rx) = pipeline(u64::MAX, 1);

    p.request_quick(&slow);
    wait_until_running(&p);
    // the user has already moved on while `slow` is still decoding
    p.request_quick(&files[1]);
    ready_for(&rx, &files[1]);
    settle(&p);
    assert!(p.cached(&slow).is_some(), "the passed image was finished, not thrown away");
    assert!(p.cached(&files[2]).is_none(), "no prefetching while quick browsing");

    // releasing the key: a normal request resumes prefetching
    p.request(&files[1], &files[2..]);
    settle(&p);
    assert!(p.cached(&files[2]).is_some());
}

#[test]
fn normal_navigation_cancels_the_image_being_decoded() {
    let dir = tempfile::tempdir().unwrap();
    let slow = write_slow_png(dir.path(), "a-slow.png");
    let files = write_pngs(dir.path(), 1);
    let (p, rx) = pipeline(u64::MAX, 1);

    p.request(&slow, &[]);
    wait_until_running(&p);
    p.request(&files[0], &[]);
    ready_for(&rx, &files[0]);
    settle(&p);
    assert!(p.cached(&slow).is_none(), "an image the user left is not kept");
    assert!(!readies(&rx).contains(&slow));
}

#[test]
fn failures_say_what_kind_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("gone.jpg");
    let junk = dir.path().join("junk.dat");
    std::fs::write(&junk, b"definitely not an image of any kind").unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);
    for (path, want) in [(&missing, iv_pipeline::FailureKind::NotFound), (&junk, iv_pipeline::FailureKind::Unsupported)]
    {
        p.request(path, &[]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
                PipelineEvent::Failed { path: p, kind, error } if p == *path => {
                    assert_eq!(kind, want, "{}: {error}", path.display());
                    break;
                }
                PipelineEvent::Ready { .. } => panic!("{} decoded", path.display()),
                _ => {}
            }
        }
    }
}

/// Holds every decode (or, with `in_probe`, every header probe) of files whose name starts with
/// `prefix` until `open` is set (ignoring cancellation, like a decoder in the middle of a long
/// pixel decode), then fails so the next decoder (image-rs) reads the file for real.
struct Gate {
    info: iv_codec::DecoderInfo,
    prefix: &'static str,
    open: Arc<AtomicBool>,
    /// Decodes waiting at the gate.
    waiting: Arc<AtomicUsize>,
    /// Names of the files that reached the gate.
    held: Arc<Mutex<Vec<String>>>,
    in_probe: bool,
}

impl Gate {
    fn hold(&self, src: &Source) {
        self.held.lock().unwrap().push(src.display_name().to_string());
        self.waiting.fetch_add(1, Ordering::AcqRel);
        while !self.open.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.waiting.fetch_sub(1, Ordering::AcqRel);
    }
}

impl iv_codec::Decoder for Gate {
    fn info(&self) -> &iv_codec::DecoderInfo {
        &self.info
    }
    fn claims(&self, src: &Source, _: FormatId) -> iv_core::Result<bool> {
        Ok(src.display_name().starts_with(self.prefix))
    }
    fn probe(&self, src: &Source, _: FormatId) -> iv_core::Result<ImageInfo> {
        if self.in_probe {
            self.hold(src);
        }
        Err(iv_core::Error::decode("gate", "probe by the next decoder"))
    }
    fn decode(&self, src: &Source, _: FormatId, _: &CancelToken) -> iv_core::Result<iv_codec::Decoded> {
        if !self.in_probe {
            self.hold(src);
        }
        Err(iv_core::Error::decode("gate", "opened"))
    }
}

fn gated_pipeline(prefix: &'static str, budget: u64, workers: usize) -> (Pipeline, Receiver<PipelineEvent>, Gated) {
    gated_pipeline_at(prefix, false, budget, workers, |_| {})
}

/// [`gated_pipeline`] holding the header probe instead of the decode when `in_probe` is set.
fn gated_pipeline_at(
    prefix: &'static str,
    in_probe: bool,
    budget: u64,
    workers: usize,
    also: impl Fn(&PipelineEvent) + Send + Sync + 'static,
) -> (Pipeline, Receiver<PipelineEvent>, Gated) {
    let gated = Gated::default();
    let mut reg = iv_codec::default_registry();
    reg.register(Arc::new(Gate {
        info: iv_codec::DecoderInfo { id: "gate", name: "gate", formats: &[FormatId::Png], priority: 1000 },
        prefix,
        open: gated.open.clone(),
        waiting: gated.waiting.clone(),
        held: gated.held.clone(),
        in_probe,
    }));
    let (p, rx) = pipeline_with(reg, budget, workers, also);
    (p, rx, gated)
}

fn pipeline_with(
    reg: iv_codec::Registry,
    budget: u64,
    workers: usize,
    also: impl Fn(&PipelineEvent) + Send + Sync + 'static,
) -> (Pipeline, Receiver<PipelineEvent>) {
    pipeline_with_hold(reg, budget, workers, None, also)
}

fn pipeline_with_hold(
    reg: iv_codec::Registry,
    budget: u64,
    workers: usize,
    hold_prefetch: Option<Duration>,
    also: impl Fn(&PipelineEvent) + Send + Sync + 'static,
) -> (Pipeline, Receiver<PipelineEvent>) {
    let (tx, rx) = channel();
    let tx = std::sync::Mutex::new(tx);
    let p = Pipeline::new(
        Arc::new(reg),
        PipelineConfig { prefetch_workers: workers, budget_bytes: budget, hold_prefetch },
        move |e| {
            also(&e);
            let _ = tx.lock().unwrap().send(e);
        },
    );
    (p, rx)
}

/// A pipeline with one blocking gate per `(prefix, in_probe)` entry; every gated file is held
/// until its own gate is opened.
fn multi_gated(
    prefixes: &[(&'static str, bool)],
    workers: usize,
    hold_prefetch: Option<Duration>,
) -> (Pipeline, Receiver<PipelineEvent>, Vec<Gated>) {
    let mut reg = iv_codec::default_registry();
    let mut gates = Vec::new();
    for (prefix, in_probe) in prefixes {
        let g = Gated::default();
        reg.register(Arc::new(Gate {
            info: iv_codec::DecoderInfo { id: prefix, name: prefix, formats: &[FormatId::Png], priority: 1000 },
            prefix,
            open: g.open.clone(),
            waiting: g.waiting.clone(),
            held: g.held.clone(),
            in_probe: *in_probe,
        }));
        gates.push(g);
    }
    let (p, rx) = pipeline_with_hold(reg, u64::MAX, workers, hold_prefetch, |_| {});
    (p, rx, gates)
}

fn failed_for(rx: &Receiver<PipelineEvent>, path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
            PipelineEvent::Failed { path: p, error, .. } if p == path => return error,
            PipelineEvent::Ready { path: p, .. } if p == path => panic!("{} decoded", p.display()),
            _ => {}
        }
    }
}

#[test]
fn a_crashing_decoder_fails_one_image_and_the_workers_carry_on() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 3);
    // a decoder panicking deep inside a third-party crate (here: in the probe, through the sink)
    let boom = files[0].clone();
    let (p, rx) = pipeline_with(iv_codec::default_registry(), u64::MAX, 1, move |e| {
        if let PipelineEvent::Probed { path, .. } = e {
            assert!(*path != boom, "index out of bounds");
        }
    });
    for _ in 0..3 {
        // more crashes than there are workers: each one would have killed its thread
        p.request(&files[0], &[]);
        let error = failed_for(&rx, &files[0]);
        assert!(error.contains("crashed") && error.contains("index out of bounds"), "{error}");
        settle(&p);
    }
    p.request(&files[1], &[]);
    ready_for(&rx, &files[1]);
    p.request(&files[2], &[]);
    ready_for(&rx, &files[2]);
    assert_eq!(p.stats().in_flight, 0, "no bookkeeping left behind by the crashes");
}

#[test]
fn a_new_image_does_not_wait_for_an_abandoned_decode() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let stuck = dir.path().join("hold.png");
    std::fs::copy(&files[0], &stuck).unwrap();
    let (p, rx, gate) = gated_pipeline("hold", u64::MAX, 1);

    p.request(&stuck, &[]);
    gate.wait_for(1);
    // Home/End or opening another file: the target is neither cached nor being prefetched
    p.request(&files[0], &[]);
    ready_for(&rx, &files[0]);
    gate.open();
    settle(&p);
}

#[test]
fn a_held_key_keeps_every_image_it_passes_while_decoding_one_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let passed: Vec<PathBuf> = (0..3)
        .map(|i| {
            let p = dir.path().join(format!("quick{i}.png"));
            std::fs::copy(&files[0], &p).unwrap();
            p
        })
        .collect();
    // free prefetch workers that could take the newer requests beside the slow decode, and a slow
    // announcement of the passed image (its worker preempted on a busy machine): the newest image
    // must still wait for it, or it would be announced, and shown, before the one passed
    let slow = passed[0].clone();
    let (p, rx, gate) = gated_pipeline_at("quick", false, u64::MAX, 3, move |e| {
        if matches!(e, PipelineEvent::Ready { path, .. } if *path == slow) {
            std::thread::sleep(Duration::from_millis(300));
        }
    });

    p.request_quick(&passed[0]);
    gate.wait_for(1);
    // key repeats while the first image is still decoding
    p.request_quick(&passed[1]);
    p.request_quick(&passed[2]);
    p.request_quick(&files[0]);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(gate.waiting.load(Ordering::Acquire), 1, "one quick-browse image decodes at a time");
    assert_eq!(p.stats().in_flight, 1, "{:?}", p.stats());

    gate.open();
    // the image decoding when the key moved on is still shown, then the newest one
    assert_eq!([next_ready(&rx), next_ready(&rx)], [passed[0].clone(), files[0].clone()]);
    settle(&p);
    assert!(p.cached(&passed[0]).is_some(), "the passed image was kept");
    let more = readies(&rx);
    assert!(!more.contains(&passed[1]) && !more.contains(&passed[2]), "skipped requests are not decoded: {more:?}");
}

#[test]
fn quick_browsing_does_not_wait_for_an_abandoned_decode() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 2);
    let stuck = dir.path().join("hold.png");
    std::fs::copy(&files[0], &stuck).unwrap();
    let (p, rx, gate) = gated_pipeline("hold", u64::MAX, 1);

    p.request(&stuck, &[]);
    gate.wait_for(1);
    // a single key press leaves `stuck` (cancelled, still in its decoder), then the key is held
    p.request(&files[0], &[]);
    ready_for(&rx, &files[0]);
    p.request_quick(&files[1]);
    ready_for(&rx, &files[1]);
    gate.open();
    settle(&p);
    assert!(p.cached(&stuck).is_none(), "the abandoned decode stays abandoned");
}

#[test]
fn going_back_to_an_image_whose_decode_was_cancelled_loads_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let back = dir.path().join("back.png");
    std::fs::copy(&files[0], &back).unwrap();
    let (p, rx, gate) = gated_pipeline("back", u64::MAX, 1);

    p.request(&back, &[]);
    gate.wait_for(1);
    p.request(&files[0], &[]); // cancels `back`, which keeps decoding
    ready_for(&rx, &files[0]);
    p.request(&back, &[]); // and back again before the cancelled decode has ended
    gate.open();
    ready_for(&rx, &back);
}

#[test]
fn prefetching_stays_within_the_budget_while_decoding() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let gated: Vec<PathBuf> = (0..3)
        .map(|i| {
            let p = dir.path().join(format!("slow{i}.png"));
            std::fs::copy(&files[0], &p).unwrap();
            p
        })
        .collect();
    // room for two neighbours being decoded at once, not three
    let budget = IMAGE_BYTES * 5 / 2;
    let (p, rx, gate) = gated_pipeline("slow", budget, 3);
    p.request(&files[0], &gated);
    ready_for(&rx, &files[0]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.stats().reserved_bytes != 2 * IMAGE_BYTES {
        assert!(Instant::now() < deadline, "{:?}", p.stats());
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(p.stats().reserved_bytes, 2 * IMAGE_BYTES, "the third waits for room");
    gate.open();
    settle(&p);
    assert_eq!(p.stats().reserved_bytes, 0);
    // the waiting one ran too (settled), and the cache kept what its budget allows, nearest first
    assert!(p.cached(&gated[0]).is_some());
    assert!(p.stats().used_bytes <= budget, "{:?}", p.stats());
}

#[test]
fn images_too_large_to_prefetch_wait_until_they_are_opened() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 2);
    let big = dir.path().join("big.png");
    image::RgbaImage::new(SIDE * 2, SIDE * 2).save(&big).unwrap();
    // a neighbour of four images' worth is over half of this budget, a small one is not
    let (p, rx) = pipeline(IMAGE_BYTES * 6, 2);
    p.request(&files[0], &[big.clone(), files[1].clone()]);
    ready_for(&rx, &files[0]);
    settle(&p);
    assert!(p.cached(&files[1]).is_some());
    assert!(p.cached(&big).is_none(), "not decoded in the background");
    // asked for again with the same neighbours: not retried
    p.request(&files[0], &[big.clone(), files[1].clone()]);
    assert_eq!(p.stats().queued, 0, "{:?}", p.stats());
    // opening it decodes it
    p.request(&big, &[]);
    ready_for(&rx, &big);
}

#[derive(Default)]
struct Gated {
    open: Arc<AtomicBool>,
    waiting: Arc<AtomicUsize>,
    held: Arc<Mutex<Vec<String>>>,
}

impl Gated {
    fn open(&self) {
        self.open.store(true, Ordering::Release);
    }

    /// Waits until `n` decodes are held at the gate.
    fn wait_for(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.waiting.load(Ordering::Acquire) < n {
            assert!(Instant::now() < deadline, "{n} decodes never reached the gate");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// A failing test still lets the held decodes finish, so dropping the pipeline does not hang.
impl Drop for Gated {
    fn drop(&mut self) {
        self.open();
    }
}

/// Reads the whole file of names starting with `prefix` first, then holds the decode until
/// `open` is set, then decodes the bytes it read: like a decoder that has the old bytes in
/// memory while the file is written over.
struct Snapshot {
    info: iv_codec::DecoderInfo,
    prefix: &'static str,
    open: Arc<AtomicBool>,
    waiting: Arc<AtomicUsize>,
}

impl iv_codec::Decoder for Snapshot {
    fn info(&self) -> &iv_codec::DecoderInfo {
        &self.info
    }
    fn claims(&self, src: &Source, _: FormatId) -> iv_core::Result<bool> {
        Ok(src.display_name().starts_with(self.prefix))
    }
    fn probe(&self, _: &Source, _: FormatId) -> iv_core::Result<ImageInfo> {
        Err(iv_core::Error::decode("snapshot", "probe by the next decoder"))
    }
    fn decode(&self, src: &Source, _: FormatId, _: &CancelToken) -> iv_core::Result<iv_codec::Decoded> {
        let bytes = src.read_all()?;
        self.waiting.fetch_add(1, Ordering::AcqRel);
        while !self.open.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        let rgba = image::load_from_memory(&bytes).map_err(|e| iv_core::Error::decode("snapshot", e))?.to_rgba8();
        let (width, height) = rgba.dimensions();
        let info = ImageInfo {
            format: FormatId::Png,
            codec: "snapshot",
            width,
            height,
            frame_count: Some(1),
            has_alpha: false,
            bits_per_channel: 8,
            orientation: iv_core::Orientation::Normal,
            icc_profile: None,
            exif: None,
        };
        let image = iv_core::ImageBuf::new(width, height, iv_core::PixelFormat::Rgba8, rgba.into_raw())?;
        Ok(iv_codec::Decoded::still(info, image))
    }
}

#[test]
fn a_file_saved_over_while_it_decodes_is_decoded_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("edited.png");
    let old = image::Rgba([10, 0, 0, 255]);
    let new = image::Rgba([200, 0, 0, 255]);
    image::RgbaImage::from_pixel(SIDE, SIDE, old).save(&file).unwrap();
    let gate = Gated::default();
    let mut reg = iv_codec::default_registry();
    reg.register(Arc::new(Snapshot {
        info: iv_codec::DecoderInfo { id: "snapshot", name: "snapshot", formats: &[FormatId::Png], priority: 1000 },
        prefix: "edited",
        open: gate.open.clone(),
        waiting: gate.waiting.clone(),
    }));
    let (p, rx) = pipeline_with(reg, u64::MAX, 1, |_| {});
    // declared after the pipeline, so a failing assertion opens the gate before the pipeline
    // waits for its workers
    let gate = gate;

    // the decode has the old bytes in hand when a save in place writes the file
    p.request(&file, &[]);
    gate.wait_for(1);
    image::RgbaImage::from_pixel(SIDE, SIDE, new).save(&file).unwrap();
    p.invalidate(&file);
    // the viewer asks for the saved file again: a fresh decode starts beside the stale one
    p.request(&file, &[]);
    gate.wait_for(2);
    gate.open();
    let shown = ready_for(&rx, &file);
    assert_eq!(&shown.image.data()[..4], &new.0, "the saved pixels are announced, not the old ones");
    settle(&p);
    // the stale decode is done once it has given back its reservation
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.stats().reserved_bytes != 0 {
        assert!(Instant::now() < deadline, "{:?}", p.stats());
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(readies(&rx).is_empty(), "the stale decode is not announced afterwards either");
    let cached = p.cached(&file).expect("the new decode is cached");
    assert_eq!(&cached.image.data()[..4], &new.0, "the cache holds the saved pixels");
}

/// Counts the decodes of files whose name starts with `prefix`, then lets the next decoder
/// (image-rs) decode them for real.
struct Counter {
    info: iv_codec::DecoderInfo,
    prefix: &'static str,
    decodes: Arc<AtomicUsize>,
}

impl iv_codec::Decoder for Counter {
    fn info(&self) -> &iv_codec::DecoderInfo {
        &self.info
    }
    fn claims(&self, src: &Source, _: FormatId) -> iv_core::Result<bool> {
        Ok(src.display_name().starts_with(self.prefix))
    }
    fn probe(&self, _: &Source, _: FormatId) -> iv_core::Result<ImageInfo> {
        Err(iv_core::Error::decode("counter", "probe by the next decoder"))
    }
    fn decode(&self, _: &Source, _: FormatId, _: &CancelToken) -> iv_core::Result<iv_codec::Decoded> {
        self.decodes.fetch_add(1, Ordering::AcqRel);
        Err(iv_core::Error::decode("counter", "counted"))
    }
}

#[test]
fn prefetching_never_decodes_what_the_budget_cannot_keep() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 14);
    let decodes = Arc::new(AtomicUsize::new(0));
    let mut reg = iv_codec::default_registry();
    reg.register(Arc::new(Counter {
        info: iv_codec::DecoderInfo { id: "counter", name: "counter", formats: &[FormatId::Png], priority: 1000 },
        prefix: "img",
        decodes: decodes.clone(),
    }));
    // the current image and two neighbours fit; the plan asks for four neighbours
    let budget = IMAGE_BYTES * 7 / 2;
    let (p, rx) = pipeline_with(reg, budget, 3, |_| {});
    let plan = |i: usize| -> Vec<PathBuf> { files[i + 1..i + 5].to_vec() };

    p.request(&files[0], &plan(0));
    ready_for(&rx, &files[0]);
    settle(&p);
    for i in 1..=8 {
        let before = decodes.load(Ordering::Acquire);
        assert!(p.request(&files[i], &plan(i)).is_some(), "step {i}: the next image was prefetched");
        settle(&p);
        assert_eq!(decodes.load(Ordering::Acquire) - before, 1, "step {i}: only the one new neighbour that fits");
        assert!(p.cached(&files[i + 1]).is_some() && p.cached(&files[i + 2]).is_some(), "step {i}");
        assert!(p.cached(&files[i + 3]).is_none(), "step {i}: one too many for the budget");
        assert!(p.stats().used_bytes <= budget, "step {i}: {:?}", p.stats());
    }
}

#[test]
fn the_cache_keeps_display_pixels_and_real_transparency() {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("deep.png");
    image::ImageBuffer::<image::Rgba<u16>, _>::from_fn(5, 3, |x, _| image::Rgba([x as u16 * 10000, 257, 65535, 65535]))
        .save(&deep)
        .unwrap();
    let opaque_rgba = dir.path().join("opaque.png");
    image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255])).save(&opaque_rgba).unwrap();
    let see_through = dir.path().join("alpha.png");
    image::RgbaImage::from_fn(4, 4, |x, _| image::Rgba([1, 2, 3, if x == 3 { 0 } else { 255 }]))
        .save(&see_through)
        .unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);

    p.request(&deep, &[]);
    let d = ready_for(&rx, &deep);
    assert_eq!(d.image.format(), iv_core::PixelFormat::Rgba8, "8-bit for the screen");
    assert_eq!(d.memory_size(), 5 * 3 * 4, "the budget counts the 8-bit pixels");
    assert_eq!(d.info.bits_per_channel, 16, "the file's own depth is still reported");
    assert_eq!(&d.image.data()[4..8], &[39, 1, 255, 255], "rounded from 16 bits");

    p.request(&opaque_rgba, &[]);
    assert!(!ready_for(&rx, &opaque_rgba).info.has_alpha, "an RGBA file without transparency");
    p.request(&see_through, &[]);
    assert!(ready_for(&rx, &see_through).info.has_alpha);
}

/// Waits for the `Probed` event of `path`, failing on its `Ready` or `Failed` first.
fn probed_for(rx: &Receiver<PipelineEvent>, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
            PipelineEvent::Probed { path: p, .. } if p == path => return,
            PipelineEvent::Ready { path: p, .. } | PipelineEvent::Failed { path: p, .. } if p == path => {
                panic!("{} finished without being probed", p.display())
            }
            _ => {}
        }
    }
}

#[test]
fn an_image_too_big_to_prefetch_loads_when_the_user_moves_onto_it_while_it_is_prefetched() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let big = dir.path().join("held-big.png");
    image::RgbaImage::new(SIDE * 2, SIDE * 2).save(&big).unwrap();
    // four images' worth: over half of this budget, so not kept as a neighbour
    let (p, rx, gate) = gated_pipeline_at("held", true, IMAGE_BYTES * 6, 1, |_| {});

    p.request(&files[0], std::slice::from_ref(&big));
    ready_for(&rx, &files[0]);
    // its prefetch is still reading the header (an archive page being inflated, say) when the
    // user steps onto it: no second job starts for it
    gate.wait_for(1);
    p.request(&big, std::slice::from_ref(&files[0]));
    gate.open();
    probed_for(&rx, &big);
    let d = ready_for(&rx, &big);
    assert_eq!(d.image.width(), SIDE * 2);
    assert!(p.cached(&big).is_some(), "kept as the image on screen");
}

#[test]
fn an_image_waiting_for_room_to_prefetch_loads_at_once_when_the_user_moves_onto_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let slow: Vec<PathBuf> = (0..3)
        .map(|i| {
            let p = dir.path().join(format!("slow{i}.png"));
            std::fs::copy(&files[0], &p).unwrap();
            p
        })
        .collect();
    // room for two neighbours being decoded at once, not three
    let budget = IMAGE_BYTES * 5 / 2;
    let (p, rx, gate) = gated_pipeline("slow", budget, 3);
    p.request(&files[0], &slow);
    ready_for(&rx, &files[0]);
    gate.wait_for(2);
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.stats()
        != (iv_pipeline::Stats {
            cached: 1,
            used_bytes: IMAGE_BYTES,
            queued: 0,
            in_flight: 3,
            reserved_bytes: 2 * IMAGE_BYTES,
        })
    {
        assert!(Instant::now() < deadline, "{:?}", p.stats());
        std::thread::sleep(Duration::from_millis(1));
    }
    // the third neighbour waits for room in the budget; the user steps onto it
    let held = gate.held.lock().unwrap().clone();
    let waiting = slow.iter().find(|s| !held.contains(&s.file_name().unwrap().to_string_lossy().into_owned())).unwrap();
    let others: Vec<PathBuf> = slow.iter().filter(|s| *s != waiting).cloned().collect();
    p.request(waiting, &others);
    // it is announced and decoded now, beside the two neighbours still decoding
    probed_for(&rx, waiting);
    gate.wait_for(3);
    gate.open();
    ready_for(&rx, waiting);
    settle(&p);
}

/// CRC-32 (IEEE) of `bytes`, for hand-made PNG chunks.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A PNG whose header declares `width` x `height`, with an empty image data chunk.
fn png_header_only(width: u32, height: u32) -> Vec<u8> {
    let chunk = |kind: &[u8], data: &[u8]| {
        let mut c = (data.len() as u32).to_be_bytes().to_vec();
        c.extend_from_slice(kind);
        c.extend_from_slice(data);
        c.extend_from_slice(&crc32(&c[4..]).to_be_bytes());
        c
    };
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(chunk(b"IHDR", &ihdr));
    // an empty zlib stream
    png.extend(chunk(b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]));
    png.extend(chunk(b"IEND", &[]));
    png
}

#[test]
fn an_image_too_large_to_open_says_so() {
    let dir = tempfile::tempdir().unwrap();
    // 6.4 GB of RGBA: more than one image buffer may take
    let huge = dir.path().join("huge.png");
    std::fs::write(&huge, png_header_only(40_000, 40_000)).unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);
    p.request(&huge, &[]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
            PipelineEvent::Failed { path, kind, error } if path == huge => {
                assert_eq!(kind, iv_pipeline::FailureKind::TooLarge { width: 40_000, height: 40_000 }, "{error}");
                break;
            }
            PipelineEvent::Ready { .. } => panic!("decoded"),
            _ => {}
        }
    }
}

/// A 64×64 PNG of one colour, tagged with `icc` when given.
fn write_tagged_png(path: &Path, px: [u8; 3], icc: Option<Vec<u8>>) {
    use image::ImageEncoder;
    let data: Vec<u8> = std::iter::repeat_n(px, (SIDE * SIDE) as usize).flatten().collect();
    let mut out = Vec::new();
    let mut enc = image::codecs::png::PngEncoder::new(&mut out);
    if let Some(icc) = icc {
        enc.set_icc_profile(icc).unwrap();
    }
    enc.write_image(&data, SIDE, SIDE, image::ExtendedColorType::Rgb8).unwrap();
    std::fs::write(path, out).unwrap();
}

fn display(profile: moxcms::ColorProfile) -> Option<Arc<iv_codec::DisplayProfile>> {
    Some(Arc::new(iv_codec::DisplayProfile::from_icc(&profile.encode().unwrap()).unwrap()))
}

fn near(a: &[u8], b: [u8; 4], tol: i32) -> bool {
    a.iter().zip(b).all(|(x, y)| (*x as i32 - y as i32).abs() <= tol)
}

#[test]
fn a_new_monitor_profile_converts_the_pixels_and_drops_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let untagged = dir.path().join("untagged.png");
    let p3_file = dir.path().join("p3.png");
    write_tagged_png(&untagged, [255, 0, 0], None);
    write_tagged_png(&p3_file, [255, 0, 0], Some(moxcms::ColorProfile::new_display_p3().encode().unwrap()));
    let (p, rx) = pipeline(u64::MAX, 1);

    // an sRGB monitor (no profile): sRGB red as it is, P3 red clipped to sRGB red
    assert!(p.display_profile().is_none());
    p.request(&untagged, &[]);
    assert_eq!(&ready_for(&rx, &untagged).image.data()[..4], &[255, 0, 0, 255]);
    p.request(&p3_file, &[]);
    assert!(near(&ready_for(&rx, &p3_file).image.data()[..4], [255, 0, 0, 255], 1));
    settle(&p);
    assert_eq!(p.stats().cached, 2);

    // the window moved onto a Display P3 monitor
    assert!(p.set_display_profile(display(moxcms::ColorProfile::new_display_p3())));
    assert_eq!(p.stats().cached, 0, "pixels converted for the old monitor are dropped");
    assert_eq!(p.stats().used_bytes, 0);
    assert!(p.cached(&untagged).is_none());
    // the same profile again (read anew, same bytes) is no change
    assert!(!p.set_display_profile(display(moxcms::ColorProfile::new_display_p3())));

    assert!(p.request(&untagged, &[]).is_none(), "decoded again for the new monitor");
    let shown = ready_for(&rx, &untagged);
    assert!(near(&shown.image.data()[..4], [234, 51, 35, 255], 3), "sRGB red on P3: {:?}", &shown.image.data()[..4]);
    assert!(shown.color_managed);
    p.request(&p3_file, &[]);
    assert_eq!(&ready_for(&rx, &p3_file).image.data()[..4], &[255, 0, 0, 255], "P3 red keeps its full gamut");

    // back onto an sRGB monitor: its profile counts as none
    assert!(p.set_display_profile(display(moxcms::ColorProfile::new_srgb())));
    assert!(p.display_profile().is_none());
    assert!(!p.set_display_profile(None));
    p.request(&untagged, &[]);
    assert_eq!(&ready_for(&rx, &untagged).image.data()[..4], &[255, 0, 0, 255]);
}

/// A decode running for the old monitor when the profile changes is dropped: the image is
/// decoded again for the new one, and the old pixels are never announced or cached.
#[test]
fn a_decode_for_the_old_monitor_is_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("held-red.png");
    write_tagged_png(&file, [255, 0, 0], None);
    let (p, rx, gate) = gated_pipeline("held", u64::MAX, 1);

    p.request(&file, &[]);
    gate.wait_for(1);
    assert!(p.set_display_profile(display(moxcms::ColorProfile::new_display_p3())));
    // the viewer asks for the image on screen again: a decode for the new monitor starts
    assert!(p.request(&file, &[]).is_none());
    gate.wait_for(2);
    gate.open();
    let shown = ready_for(&rx, &file);
    assert!(near(&shown.image.data()[..4], [234, 51, 35, 255], 3), "{:?}", &shown.image.data()[..4]);
    settle(&p);
    let deadline = Instant::now() + Duration::from_secs(10);
    while p.stats().reserved_bytes != 0 {
        assert!(Instant::now() < deadline, "{:?}", p.stats());
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(readies(&rx).is_empty(), "the decode for the old monitor is not announced");
    let cached = p.cached(&file).expect("the new decode is cached");
    assert!(near(&cached.image.data()[..4], [234, 51, 35, 255], 3), "the cache holds the new monitor's pixels");
}

// --- animated GIF / WebP / APNG previews and cache budgets ------------------------------------

const ANIM_SIDE: u32 = 16;

fn anim_solid(c: [u8; 4]) -> image::RgbaImage {
    image::RgbaImage::from_pixel(ANIM_SIDE, ANIM_SIDE, image::Rgba(c))
}

fn anim_colour(i: usize) -> [u8; 4] {
    let i = i as u8;
    [i.wrapping_mul(70).wrapping_add(20), 230u8.wrapping_sub(i.wrapping_mul(35)), 60, 255]
}

fn anim_gif(frames: usize, colours: &[[u8; 4]]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = image::codecs::gif::GifEncoder::new(&mut out);
        enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
        for i in 0..frames {
            let c = colours.get(i).copied().unwrap_or_else(|| anim_colour(i));
            enc.encode_frame(image::Frame::from_parts(anim_solid(c), 0, 0, image::Delay::from_numer_denom_ms(50, 1)))
                .unwrap();
        }
    }
    out
}

fn anim_png(frames: usize) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, ANIM_SIDE, ANIM_SIDE);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_animated(frames as u32, 0).unwrap();
        let mut w = enc.write_header().unwrap();
        for i in 0..frames {
            w.set_frame_delay(50, 1000).unwrap();
            w.write_image_data(anim_solid(anim_colour(i)).as_raw()).unwrap();
        }
        w.finish().unwrap();
    }
    out
}

fn anim_le24(v: u32) -> [u8; 3] {
    let b = v.to_le_bytes();
    [b[0], b[1], b[2]]
}

fn anim_chunk(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut c = tag.to_vec();
    c.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    c.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        c.push(0);
    }
    c
}

fn anim_webp(colours: &[[u8; 4]], icc: Option<&[u8]>) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    let mut flags = 0x02 | 0x10; // animation + alpha
    if icc.is_some() {
        flags |= 0x20; // ICC profile
    }
    let mut vp8x = vec![flags, 0, 0, 0];
    vp8x.extend_from_slice(&anim_le24(ANIM_SIDE - 1));
    vp8x.extend_from_slice(&anim_le24(ANIM_SIDE - 1));
    body.extend(anim_chunk(b"VP8X", &vp8x));
    if let Some(icc) = icc {
        body.extend(anim_chunk(b"ICCP", icc));
    }
    body.extend(anim_chunk(b"ANIM", &[0; 6]));
    for c in colours {
        let mut still = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(anim_solid(*c)).write_to(&mut still, image::ImageFormat::WebP).unwrap();
        let still = still.into_inner();
        let mut anmf = Vec::new();
        anmf.extend_from_slice(&anim_le24(0));
        anmf.extend_from_slice(&anim_le24(0));
        anmf.extend_from_slice(&anim_le24(ANIM_SIDE - 1));
        anmf.extend_from_slice(&anim_le24(ANIM_SIDE - 1));
        anmf.extend_from_slice(&anim_le24(50));
        anmf.push(0b10);
        anmf.extend_from_slice(&still[12..]);
        body.extend(anim_chunk(b"ANMF", &anmf));
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    out
}

/// Receives events until `path`'s `Ready`, returning the preview (if any) and decoded image.
fn preview_and_ready(rx: &Receiver<PipelineEvent>, path: &Path) -> (Option<iv_core::ImageBuf>, Arc<iv_codec::Decoded>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut preview = None;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("an event") {
            PipelineEvent::Probed { path: p, .. } if p == path => {}
            PipelineEvent::Preview { path: p, image } if p == path => preview = Some(image),
            PipelineEvent::Ready { path: p, decoded, .. } if p == path => return (preview, decoded),
            PipelineEvent::Failed { path: p, error, .. } if p == path => panic!("{error}"),
            _ => {}
        }
    }
}

#[test]
fn animation_preview_is_announced_before_full_decode() {
    let dir = tempfile::tempdir().unwrap();
    let gif = dir.path().join("a.gif");
    let png = dir.path().join("a.png");
    let webp = dir.path().join("a.webp");
    std::fs::write(&gif, anim_gif(3, &[])).unwrap();
    std::fs::write(&png, anim_png(3)).unwrap();
    std::fs::write(&webp, anim_webp(&[anim_colour(0), anim_colour(1), anim_colour(2)], None)).unwrap();

    for path in [&gif, &png, &webp] {
        let (p, rx) = pipeline(u64::MAX, 1);
        p.request(path, &[]);
        let (preview, decoded) = preview_and_ready(&rx, path);
        let preview = preview.unwrap_or_else(|| panic!("{}: preview before ready", path.display()));
        let first = &decoded.animation.as_ref().expect("animation").frames[0].image;
        assert_eq!((preview.width(), preview.height()), (ANIM_SIDE, ANIM_SIDE));
        assert_eq!(preview.data(), first.data(), "{}: preview is frame 0", path.display());
        assert!(!p.cached(path).unwrap().info.frame_count.is_none(), "{}: count known", path.display());
        settle(&p);
    }

    // a single-frame GIF has no animation preview event
    let one = dir.path().join("one.gif");
    std::fs::write(&one, anim_gif(1, &[])).unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);
    p.request(&one, &[]);
    let (preview, decoded) = preview_and_ready(&rx, &one);
    assert!(preview.is_none(), "no preview for a still GIF");
    assert!(decoded.animation.is_none());
    settle(&p);
}

#[test]
fn an_animation_over_half_the_budget_is_not_prefetched() {
    let dir = tempfile::tempdir().unwrap();
    // five 16x16 frames: 5 * 1024 = 5120 cached bytes, over half of the 8000-byte budget
    let bytes = anim_gif(5, &[]);
    let files: Vec<PathBuf> = (0..4)
        .map(|i| {
            let p = dir.path().join(format!("a{i}.gif"));
            std::fs::write(&p, &bytes).unwrap();
            p
        })
        .collect();
    let budget = 8000u64;
    let (p, rx) = pipeline(budget, 3);
    p.request(&files[0], &files[1..]);
    let first = ready_for(&rx, &files[0]);
    assert_eq!(first.animation.as_ref().unwrap().frames.len(), 5);
    settle(&p);
    for f in &files[1..] {
        assert!(p.cached(f).is_none(), "{} must not be prefetched", f.display());
    }
    assert_eq!(p.stats().cached, 1);
    assert!(p.stats().used_bytes <= budget, "{:?}", p.stats());
    assert_eq!(p.stats().reserved_bytes, 0);

    // opening one decodes it on demand, with its preview before the full decode
    p.request(&files[1], &[]);
    let (preview, decoded) = preview_and_ready(&rx, &files[1]);
    assert!(preview.is_some());
    assert_eq!(decoded.animation.as_ref().unwrap().frames.len(), 5);
    settle(&p);
}

#[test]
fn a_wide_gamut_animation_preview_matches_the_full_decode() {
    let dir = tempfile::tempdir().unwrap();
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    // P3 (234, 51, 35) is sRGB red; the second frame is another P3 colour
    let file = dir.path().join("p3.webp");
    std::fs::write(&file, anim_webp(&[[234, 51, 35, 255], [10, 200, 40, 255]], Some(&p3))).unwrap();
    let (p, rx) = pipeline(u64::MAX, 1);
    assert!(p.display_profile().is_none());
    p.request(&file, &[]);
    let (preview, decoded) = preview_and_ready(&rx, &file);
    let preview = preview.expect("preview before ready");
    assert_eq!(preview.data(), decoded.image.data(), "preview and full frame 0 match after colour management");
    assert!(near(&preview.data()[..4], [255, 0, 0, 255], 4), "preview converted to sRGB: {:?}", &preview.data()[..4]);
    settle(&p);

    // and on a Display P3 monitor the P3 pixels pass through, still matching the full decode
    let (p, rx) = pipeline(u64::MAX, 1);
    assert!(p.set_display_profile(display(moxcms::ColorProfile::new_display_p3())));
    p.request(&file, &[]);
    let (preview, decoded) = preview_and_ready(&rx, &file);
    let preview = preview.expect("preview before ready");
    assert_eq!(preview.data(), decoded.image.data(), "same pixels on a P3 monitor");
    assert!(near(&preview.data()[..4], [234, 51, 35, 255], 2), "{:?}", &preview.data()[..4]);
    settle(&p);
}

/// Copies `files[0]` to `dir/name`, so the test has a file whose name has a chosen prefix.
fn copy_as(dir: &Path, files: &[PathBuf], idx: usize, name: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::copy(&files[idx], &p).unwrap();
    p
}

#[test]
fn jxl_prefetch_waits_for_shown_then_runs_one_at_a_time_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    // The hold is chosen by the .jxl extension; the gated decoder handles the PNG bytes inside.
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let n1 = copy_as(dir.path(), &files, 0, "n1.jxl");
    let n2 = copy_as(dir.path(), &files, 0, "n2.jxl");
    // Long hold so only `shown` releases it.
    let (p, rx, gates) =
        multi_gated(&[("fg", false), ("n1", false), ("n2", false)], 3, Some(Duration::from_secs(3600)));

    p.request(&fg, &[n1.clone(), n2.clone()]);
    gates[0].wait_for(1);
    assert_eq!(gates[1].waiting.load(Ordering::Acquire), 0, "no neighbour starts while foreground decodes");
    assert_eq!(gates[2].waiting.load(Ordering::Acquire), 0);
    assert_eq!(p.stats().in_flight, 1, "{:?}", p.stats());

    gates[0].open();
    ready_for(&rx, &fg);
    // Foreground is announced, but its first frame has not been shown: prefetch is still held.
    assert_eq!(gates[1].waiting.load(Ordering::Acquire), 0, "no neighbour starts before shown");
    assert_eq!(p.stats().in_flight, 0, "{:?}", p.stats());

    p.shown(&fg);
    gates[1].wait_for(1); // nearest first
    assert_eq!(gates[2].waiting.load(Ordering::Acquire), 0, "one JXL neighbour at a time");
    gates[1].open();
    gates[2].wait_for(1);
    gates[2].open();
    settle(&p);
    assert!(p.cached(&n1).is_some());
    assert!(p.cached(&n2).is_some());
}

#[test]
fn non_jxl_with_hold_config_prefetches_during_the_foreground_decode() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.png");
    let nb = copy_as(dir.path(), &files, 0, "nb.png");
    let (p, rx, gates) = multi_gated(&[("fg", false), ("nb", false)], 2, Some(Duration::from_secs(3600)));
    p.request(&fg, std::slice::from_ref(&nb));
    gates[0].wait_for(1);
    gates[1].wait_for(1); // other formats take the old path: neighbour starts right away
    gates[0].open();
    gates[1].open();
    ready_for(&rx, &fg);
    p.shown(&fg);
    settle(&p);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn shown_for_another_plan_or_path_does_not_release() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 0, "nb.jxl");
    let other = copy_as(dir.path(), &files, 0, "other.jxl");
    let n2 = copy_as(dir.path(), &files, 0, "n2.jxl");
    let (p, rx, gates) = multi_gated(
        &[("fg", false), ("nb", false), ("other", false), ("n2", false)],
        1,
        Some(Duration::from_secs(3600)),
    );
    p.request(&fg, std::slice::from_ref(&nb));
    gates[0].wait_for(1);
    gates[0].open();
    ready_for(&rx, &fg);
    p.shown(&other);
    assert_eq!(gates[1].waiting.load(Ordering::Acquire), 0, "a shown for another path is ignored");
    // a new plan with its own hold: a shown for the old image must not release it
    p.request(&other, std::slice::from_ref(&n2));
    gates[2].wait_for(1);
    gates[2].open();
    ready_for(&rx, &other);
    p.shown(&fg);
    assert_eq!(gates[3].waiting.load(Ordering::Acquire), 0, "a shown for a path no longer current is ignored");
    p.shown(&other);
    gates[3].wait_for(1);
    gates[3].open();
    settle(&p);
    assert!(p.cached(&n2).is_some());
}

#[test]
fn fallback_starts_prefetch_when_shown_never_comes() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 2);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 1, "nb.jxl");
    let (p, rx) =
        pipeline_with_hold(iv_codec::default_registry(), u64::MAX, 1, Some(Duration::from_millis(50)), |_| {});
    p.request(&fg, std::slice::from_ref(&nb));
    ready_for(&rx, &fg);
    // no `shown`: the timeout after Ready must let the neighbour decode on its own
    ready_for(&rx, &nb);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn a_cached_current_image_does_not_hold_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 2);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 1, "nb.jxl");
    let (p, rx) =
        pipeline_with_hold(iv_codec::default_registry(), u64::MAX, 1, Some(Duration::from_secs(3600)), |_| {});
    p.request(&fg, &[]);
    ready_for(&rx, &fg);
    p.shown(&fg);
    // now a hit: no foreground decode, so no hold; the neighbour starts without `shown`
    assert!(p.request(&fg, std::slice::from_ref(&nb)).is_some());
    ready_for(&rx, &nb);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn a_failed_foreground_releases_the_hold() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let bad = dir.path().join("bad.jxl");
    std::fs::write(&bad, b"\x89PNG\r\n\x1a\nnot really").unwrap();
    let nb = copy_as(dir.path(), &files, 0, "nb.jxl");
    let (p, rx) =
        pipeline_with_hold(iv_codec::default_registry(), u64::MAX, 1, Some(Duration::from_secs(3600)), |_| {});
    p.request(&bad, std::slice::from_ref(&nb));
    failed_for(&rx, &bad);
    ready_for(&rx, &nb);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn navigating_onto_a_queued_neighbour_loads_it_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 0, "nb.jxl");
    let (p, rx, gates) = multi_gated(&[("fg", false), ("nb", false)], 1, Some(Duration::from_secs(3600)));
    p.request(&fg, std::slice::from_ref(&nb));
    gates[0].open();
    ready_for(&rx, &fg);
    assert_eq!(gates[1].waiting.load(Ordering::Acquire), 0, "neighbour is still queued behind the hold");
    p.request(&nb, &[]);
    gates[1].wait_for(1);
    gates[1].open();
    ready_for(&rx, &nb);
    p.shown(&nb);
    settle(&p);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn navigating_onto_a_running_prefetch_finishes_it_as_the_load() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 0, "nb.jxl");
    let (p, rx, gates) = multi_gated(&[("fg", false), ("nb", false)], 1, Some(Duration::from_secs(3600)));
    p.request(&fg, std::slice::from_ref(&nb));
    gates[0].open();
    ready_for(&rx, &fg);
    p.shown(&fg);
    gates[1].wait_for(1);
    p.request(&nb, &[]);
    gates[1].open();
    ready_for(&rx, &nb);
    p.shown(&nb);
    settle(&p);
    assert!(p.cached(&nb).is_some());
}

#[test]
fn a_foreground_request_overtakes_a_queued_jxl_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let n1 = copy_as(dir.path(), &files, 0, "n1.jxl");
    let n2 = copy_as(dir.path(), &files, 0, "n2.jxl");
    let (p, rx, gates) =
        multi_gated(&[("fg", false), ("n1", false), ("n2", false)], 2, Some(Duration::from_secs(3600)));
    p.request(&fg, &[n1.clone(), n2.clone()]);
    gates[0].open();
    ready_for(&rx, &fg);
    p.shown(&fg);
    gates[1].wait_for(1);
    assert_eq!(gates[2].waiting.load(Ordering::Acquire), 0, "second neighbour waits behind the first");
    p.request(&n2, &[]);
    gates[2].wait_for(1); // foreground job starts even while n1 is still decoding
    gates[1].open();
    gates[2].open();
    ready_for(&rx, &n2);
    p.shown(&n2);
    settle(&p);
    assert!(p.cached(&n2).is_some());
}

#[test]
fn dropping_a_held_pipeline_does_not_wait_for_the_hold_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let n1 = copy_as(dir.path(), &files, 0, "n1.jxl");
    let n2 = copy_as(dir.path(), &files, 0, "n2.jxl");
    let (p, rx) =
        pipeline_with_hold(iv_codec::default_registry(), u64::MAX, 2, Some(Duration::from_secs(3600)), |_| {});
    p.request(&fg, &[n1, n2]);
    ready_for(&rx, &fg);
    // a hold is active and both prefetch workers are waiting on it for an hour
    let t = Instant::now();
    drop(p);
    assert!(t.elapsed() < Duration::from_secs(2), "drop waited {:?}", t.elapsed());
}

#[test]
fn quick_browsing_clears_a_hold() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 2);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let other = copy_as(dir.path(), &files, 1, "other.jxl");
    let (p, rx) =
        pipeline_with_hold(iv_codec::default_registry(), u64::MAX, 1, Some(Duration::from_secs(3600)), |_| {});
    p.request(&fg, std::slice::from_ref(&other));
    ready_for(&rx, &fg);
    p.request_quick(&fg);
    p.request_quick(&other);
    ready_for(&rx, &other);
}

#[test]
fn without_hold_prefetch_neighbours_start_during_a_foreground_decode() {
    let dir = tempfile::tempdir().unwrap();
    let files = write_pngs(dir.path(), 1);
    let fg = copy_as(dir.path(), &files, 0, "fg.jxl");
    let nb = copy_as(dir.path(), &files, 0, "nb.jxl");
    let (p, rx, gates) = multi_gated(&[("fg", false), ("nb", false)], 2, None);
    p.request(&fg, std::slice::from_ref(&nb));
    gates[0].wait_for(1);
    gates[1].wait_for(1); // no hold configuration: the neighbour starts right away
    gates[0].open();
    gates[1].open();
    ready_for(&rx, &fg);
    settle(&p);
    assert!(p.cached(&nb).is_some());
}
