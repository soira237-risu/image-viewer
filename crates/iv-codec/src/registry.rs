use std::sync::Arc;

use iv_core::panic::catch;
use iv_core::{CancelToken, Error, FormatId, ImageBuf, ImageInfo, Result, Source};

use crate::builtin::cancel_io::with_cancel;
use crate::color::DisplayProfile;
use crate::decoder::{Decoded, Decoder, FirstFrame};
use crate::metadata::Metadata;
use crate::sniff::{SNIFF_LEN, sniff};

/// How a source's format was determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identified {
    pub format: FormatId,
    /// `true` when the content signature decided the format, `false` when only the extension did.
    pub by_content: bool,
    /// The format the file's extension claims, if it names a known format.
    pub extension_format: Option<FormatId>,
}

impl Identified {
    /// The content says one format and the extension another (e.g. a WebP named `.jpg`).
    pub fn extension_mismatch(&self) -> bool {
        self.by_content && self.extension_format.is_some_and(|ext| ext != self.format)
    }
}

/// Holds the registered decoders and picks one per source.
///
/// Selection: identify the format (content first, extension as fallback), then try every
/// decoder claiming that format in descending priority (registration order breaks ties). A
/// decoder that errors falls through to the next; cancellation stops the chain at once. A
/// decoder that panics on a malformed file counts as one that errored ([`Error::Panicked`]), so
/// the thread calling the registry survives it.
#[derive(Default)]
pub struct Registry {
    decoders: Vec<Arc<dyn Decoder>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, decoder: Arc<dyn Decoder>) {
        assert!(
            !self.decoders.iter().any(|d| d.info().id == decoder.info().id),
            "decoder '{}' registered twice",
            decoder.info().id
        );
        // stable sort keeps registration order among equal priorities
        self.decoders.push(decoder);
        self.decoders.sort_by_key(|d| std::cmp::Reverse(d.info().priority));
    }

    /// Registered decoders in selection order.
    pub fn decoders(&self) -> impl Iterator<Item = &Arc<dyn Decoder>> {
        self.decoders.iter()
    }

    /// Decoders that claim `format`, in the order they will be tried.
    pub fn decoders_for(&self, format: FormatId) -> impl Iterator<Item = &Arc<dyn Decoder>> {
        self.decoders.iter().filter(move |d| d.info().formats.contains(&format))
    }

    /// Formats at least one registered decoder claims.
    pub fn supported_formats(&self) -> Vec<FormatId> {
        FormatId::ALL.into_iter().filter(|f| self.decoders_for(*f).next().is_some()).collect()
    }

    /// Determines the format of `src` from its content, falling back to its extension.
    pub fn identify(&self, src: &Source) -> Result<Identified> {
        let head = src.read_head(SNIFF_LEN)?;
        let extension_format = src.extension().as_deref().and_then(FormatId::from_extension);
        match sniff(&head) {
            // DNG, NEF, CR2, ARW … are TIFF containers; the RAW extension tells them apart
            Some(FormatId::Tiff) if extension_format == Some(FormatId::Raw) => {
                Ok(Identified { format: FormatId::Raw, by_content: true, extension_format })
            }
            Some(format) => Ok(Identified { format, by_content: true, extension_format }),
            None => match extension_format {
                Some(format) => Ok(Identified { format, by_content: false, extension_format }),
                None => Err(Error::UnsupportedFormat),
            },
        }
    }

    /// Probes with the first decoder that succeeds.
    pub fn probe(&self, src: &Source) -> Result<ImageInfo> {
        let id = self.identify(src)?;
        let never = CancelToken::never();
        self.try_each(src, id.format, &never, |d| d.probe(src, id.format))
    }

    /// Decodes without colour management: pixels stay in the file's colour space, described by
    /// `info.icc_profile`. Used when saving, so a wide-gamut photo keeps its gamut.
    pub fn decode_unmanaged(&self, src: &Source, cancel: &CancelToken) -> Result<Decoded> {
        let id = self.identify(src)?;
        self.try_each(src, id.format, cancel, |d| d.decode(src, id.format, cancel))
    }

    /// Like [`Self::decode_unmanaged`], but only the first frame of an animation is decoded;
    /// the other frames are counted from the container without decoding their pixels.
    pub fn decode_unmanaged_first_frame(&self, src: &Source, cancel: &CancelToken) -> Result<FirstFrame> {
        let id = self.identify(src)?;
        self.try_each(src, id.format, cancel, |d| d.decode_first_frame(src, id.format, cancel))
    }

    /// Decodes with the first decoder that succeeds. Pixels with an embedded RGB ICC profile come
    /// back converted to sRGB (`Decoded::color_managed`); `info.icc_profile` still describes the
    /// file.
    pub fn decode(&self, src: &Source, cancel: &CancelToken) -> Result<Decoded> {
        self.decode_for_display(src, cancel, None)
    }

    /// [`Self::decode`] for showing on a monitor whose colour space is `display`: pixels come back
    /// converted from the file's profile (sRGB when it has none) straight to the monitor's
    /// ([`crate::color::to_display`]). With no display profile, or an sRGB one, the same as
    /// [`Self::decode`]. For the screen only: never for pixels that are saved.
    pub fn decode_for_display(
        &self,
        src: &Source,
        cancel: &CancelToken,
        display: Option<&DisplayProfile>,
    ) -> Result<Decoded> {
        let id = self.identify(src)?;
        let mut decoded = self.try_each(src, id.format, cancel, |d| d.decode(src, id.format, cancel))?;
        cancel.check()?;
        decoded.color_managed =
            catch("colour management", || Ok(crate::color::to_display(&mut decoded, display).is_ok()))?;
        Ok(decoded)
    }

    /// Like [`Self::decode`], but only the first frame of an animation is decoded.
    pub fn decode_first_frame(&self, src: &Source, cancel: &CancelToken) -> Result<FirstFrame> {
        self.decode_for_display_first_frame(src, cancel, None)
    }

    /// [`Self::decode_first_frame`] for showing on a monitor whose colour space is `display`:
    /// the same colour management as [`Self::decode_for_display`], on the first frame only.
    pub fn decode_for_display_first_frame(
        &self,
        src: &Source,
        cancel: &CancelToken,
        display: Option<&DisplayProfile>,
    ) -> Result<FirstFrame> {
        let id = self.identify(src)?;
        let mut first = self.try_each(src, id.format, cancel, |d| d.decode_first_frame(src, id.format, cancel))?;
        cancel.check()?;
        first.decoded.color_managed =
            catch("colour management", || Ok(crate::color::to_display(&mut first.decoded, display).is_ok()))?;
        Ok(first)
    }

    /// Everything known about `src` beyond its pixels: what probing finds (EXIF, ICC profile),
    /// made readable, the container's text entries, XMP and HDR description, and what an AI
    /// generator recorded ([`crate::ai_meta`]). For one file on demand (the metadata window, `iv
    /// meta`): probing and decoding never read any of this.
    ///
    /// Stealth metadata hides in the pixels: `decoded_pixels` are the stored pixels of the first
    /// frame when the caller has them (the viewer does), read in a few milliseconds; without them
    /// a PNG or lossless WebP with alpha is decoded here, and only when its chunks hold no AI
    /// metadata.
    pub fn metadata(&self, src: &Source, decoded_pixels: Option<&ImageBuf>) -> Result<Metadata> {
        let info = self.probe(src)?;
        catch("metadata reader", || {
            let container = crate::metadata::read_container(src, info.format);
            let decode = || self.decode_unmanaged(src, &CancelToken::never()).ok().map(|d| d.image);
            Ok(Metadata::build(info, src.len().ok(), container, decoded_pixels, decode))
        })
    }

    /// The first preview any decoder for the format can produce cheaply.
    pub fn preview(&self, src: &Source, target_side: u32, cancel: &CancelToken) -> Result<Option<ImageBuf>> {
        let id = self.identify(src)?;
        for d in self.decoders_for(id.format) {
            cancel.check()?;
            let codec = d.info().id;
            if !catch(codec, || with_cancel(cancel, || d.claims(src, id.format))).unwrap_or(false) {
                continue;
            }
            match catch(codec, || with_cancel(cancel, || d.preview(src, id.format, target_side, cancel))) {
                Ok(Some(img)) => {
                    cancel.check()?;
                    return Ok(Some(img));
                }
                Ok(None) => {}
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) if cancel.is_cancelled() => return Err(Error::Cancelled),
                // a broken embedded thumbnail must not block the real decode
                Err(_) => {}
            }
        }
        Ok(None)
    }

    fn try_each<T>(
        &self,
        src: &Source,
        format: FormatId,
        cancel: &CancelToken,
        mut f: impl FnMut(&dyn Decoder) -> Result<T>,
    ) -> Result<T> {
        let mut failures = Vec::new();
        // a decoder that needs an uninstalled system codec names the real fix, so it wins over the
        // others' failures; next, an image too large for one buffer is the reason it cannot be
        // opened whatever the other decoders said
        let mut codec_missing = false;
        let mut too_large = None;
        for d in self.decoders_for(format) {
            let codec = d.info().id;
            match catch(codec, || with_cancel(cancel, || d.claims(src, format))) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    failures.push(format!("{}: {e}", d.info().id));
                    continue;
                }
            }
            match catch(codec, || with_cancel(cancel, || f(d.as_ref()))) {
                Ok(v) => {
                    cancel.check()?;
                    return Ok(v);
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(_) if cancel.is_cancelled() => return Err(Error::Cancelled),
                Err(e) => {
                    codec_missing |= matches!(e, Error::CodecMissing { .. });
                    failures.push(format!("{}: {e}", d.info().id));
                    if let Error::TooLarge { width, height, bytes } = e
                        && too_large.is_none()
                    {
                        too_large = Some(Error::TooLarge { width, height, bytes });
                    }
                }
            }
        }
        if codec_missing {
            return Err(Error::CodecMissing { format });
        }
        if let Some(e) = too_large {
            return Err(e);
        }
        let reason = if failures.is_empty() { "no decoder registered".to_string() } else { failures.join("; ") };
        Err(Error::NoDecoder { format, reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::DecoderInfo;

    /// Fails every probe and decode with `error`.
    struct Failing {
        info: DecoderInfo,
        error: MakeError,
    }

    impl Decoder for Failing {
        fn info(&self) -> &DecoderInfo {
            &self.info
        }
        fn probe(&self, _: &Source, _: FormatId) -> Result<ImageInfo> {
            Err((self.error)())
        }
        fn decode(&self, _: &Source, _: FormatId, _: &CancelToken) -> Result<Decoded> {
            Err((self.error)())
        }
    }

    /// Makes the error a decoder fails with.
    type MakeError = fn() -> Error;

    fn registry(errors: &[(&'static str, MakeError)]) -> Registry {
        let mut reg = Registry::new();
        for (i, (id, error)) in errors.iter().enumerate() {
            let info = DecoderInfo { id, name: id, formats: &[FormatId::Png], priority: 100 - i as i32 };
            reg.register(Arc::new(Failing { info, error: *error }));
        }
        reg
    }

    fn big() -> Error {
        Error::TooLarge { width: 70_000, height: 70_000, bytes: 70_000 * 70_000 * 4 }
    }

    fn broken() -> Error {
        Error::decode("other", "bad chunk")
    }

    #[test]
    fn an_image_too_large_for_any_decoder_says_so() {
        let src = Source::from_bytes("a.png", b"\x89PNG\r\n\x1a\n rest".to_vec());
        let cancel = CancelToken::never();
        // whichever decoder found it too large, and whatever the others said
        for reg in [registry(&[("first", big), ("second", broken)]), registry(&[("first", broken), ("second", big)])] {
            assert!(matches!(reg.probe(&src), Err(Error::TooLarge { width: 70_000, height: 70_000, .. })));
            assert!(matches!(reg.decode(&src, &cancel), Err(Error::TooLarge { width: 70_000, .. })));
            assert!(matches!(reg.decode_unmanaged(&src, &cancel), Err(Error::TooLarge { .. })));
        }
        // a missing system codec still names the real fix
        let reg = registry(&[("first", big), ("second", || Error::CodecMissing { format: FormatId::Png })]);
        assert!(matches!(reg.decode(&src, &cancel), Err(Error::CodecMissing { .. })));
        // other failures stay a list of what each decoder said
        let reg = registry(&[("first", broken)]);
        assert!(matches!(reg.decode(&src, &cancel), Err(Error::NoDecoder { .. })));
    }
}
