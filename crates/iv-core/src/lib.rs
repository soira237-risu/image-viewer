//! Core types shared by every image-viewer crate.
//!
//! Nothing in here depends on a codec, a GPU or a window, so the whole pipeline can be driven
//! from the CLI and from tests.

mod cancel;
mod error;
mod format;
mod image;
mod info;
pub mod panic;
mod source;
mod tone;

pub use cancel::CancelToken;
pub use error::{Error, Result};
pub use format::FormatId;
pub use image::MAX_BUFFER_BYTES;
pub use image::{ImageBuf, PixelFormat, srgb_decode, srgb_encode};
pub use info::{ImageInfo, Orientation};
pub use source::{MAX_SOURCE_BYTES, Source, SourceReader};
pub use tone::{HdrGain, PeakHistogram, ToneCurve, hdr_peak};

/// Pixels at which a pass over an image is split across rayon threads: below this the image is
/// small enough that scheduling costs more than the work it saves.
const PARALLEL_PIXELS: usize = 64 * 1024;

/// Whether a pass over `pixels` pixels should be split across threads: large images only, and
/// only when the pool has more than one thread (one thread would run serially plus scheduling).
pub(crate) fn split_across_threads(pixels: usize) -> bool {
    pixels >= PARALLEL_PIXELS && rayon::current_num_threads() > 1
}
