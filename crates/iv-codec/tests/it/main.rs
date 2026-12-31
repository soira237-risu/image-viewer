//! The integration tests of iv-codec, one module per area, linked into a single test binary: each
//! file under tests/ would otherwise be its own executable carrying every codec (a link step and
//! tens of MB of target/ apiece).

mod animation;
mod avif;
mod cancel;
mod color;
mod decode;
mod encode;
mod hdr;
mod metadata;
mod png_regression;

/// File builders shared by several modules (and by iv-pipeline's tests).
mod support {
    pub mod avif_props;
    pub mod gain_map;
}
