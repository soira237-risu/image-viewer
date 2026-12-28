//! Edit operations and the undoable stack holding them.

use std::sync::Arc;

use iv_core::Orientation;
use rayon::prelude::*;

/// A rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Tone adjustments, applied to sRGB-encoded values in 0..1, in this order:
/// brightness (added), contrast (around mid-grey), gamma, colour temperature (warm/cool shift),
/// saturation (around Rec.709 luma). All zero (gamma one) is the identity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Adjust {
    /// −1..1, added to every channel.
    pub brightness: f32,
    /// −1..1; the slope around 0.5 is `1 + contrast`.
    pub contrast: f32,
    /// 0.1..10; values are raised to `1 / gamma`.
    pub gamma: f32,
    /// −1..1; −1 is greyscale, 1 doubles colourfulness.
    pub saturation: f32,
    /// −1..1; negative cools (blue), positive warms (amber).
    pub temperature: f32,
}

impl Default for Adjust {
    fn default() -> Self {
        Self { brightness: 0.0, contrast: 0.0, gamma: 1.0, saturation: 0.0, temperature: 0.0 }
    }
}

impl Adjust {
    pub fn is_identity(&self) -> bool {
        *self == Adjust::default()
    }

    /// Maps one pixel's colour channels (0..1); alpha is not touched.
    pub fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        self.mix(rgb.map(|c| self.tone(c)))
    }

    /// Brightness, contrast and gamma: the per-channel part of [`Self::apply`].
    fn tone(&self, c: f32) -> f32 {
        let c = c + self.brightness;
        let c = ((c - 0.5) * (1.0 + self.contrast) + 0.5).clamp(0.0, 1.0);
        let gamma = self.gamma.clamp(0.1, 10.0);
        // x^1 is x: skip the power at the default gamma
        if gamma == 1.0 { c } else { c.powf(1.0 / gamma) }
    }

    /// Colour temperature and saturation around Rec.709 luma: the part of [`Self::apply`] that
    /// mixes channels (all within 0..1). When both are zero it leaves the channels untouched.
    fn mix(&self, [mut r, mut g, mut b]: [f32; 3]) -> [f32; 3] {
        if self.temperature != 0.0 {
            let t = self.temperature.clamp(-1.0, 1.0);
            r = (r + t * 0.14).clamp(0.0, 1.0);
            g = (g + t * 0.02).clamp(0.0, 1.0);
            b = (b - t * 0.14).clamp(0.0, 1.0);
        }
        if self.saturation == 0.0 {
            return [r, g, b];
        }
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let s = 1.0 + self.saturation;
        [r, g, b].map(|c| (luma + (c - luma) * s).clamp(0.0, 1.0))
    }
}

/// Colour temperature and saturation of one adjustment, with every constant the per-pixel
/// arithmetic uses computed once.
#[derive(Clone, Copy, Debug)]
struct MixStep {
    has_temp: bool,
    tr: f32,
    tg: f32,
    has_sat: bool,
    s: f32,
}

impl MixStep {
    fn from_adjust(a: &Adjust) -> Self {
        let t = a.temperature.clamp(-1.0, 1.0);
        Self {
            has_temp: a.temperature != 0.0,
            tr: t * 0.14,
            tg: t * 0.02,
            has_sat: a.saturation != 0.0,
            s: 1.0 + a.saturation,
        }
    }

    #[inline(always)]
    fn mix(&self, [mut r, mut g, mut b]: [f32; 3]) -> [f32; 3] {
        if self.has_temp {
            r = (r + self.tr).clamp(0.0, 1.0);
            g = (g + self.tg).clamp(0.0, 1.0);
            b = (b - self.tr).clamp(0.0, 1.0);
        }
        if !self.has_sat {
            return [r, g, b];
        }
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let s = self.s;
        [r, g, b].map(|c| (luma + (c - luma) * s).clamp(0.0, 1.0))
    }
}

/// The per-channel tone curve of one adjustment, precomputed into the exact constants the
/// original arithmetic uses.
#[derive(Clone, Copy, Debug)]
struct ToneStep {
    b: f32,
    scale: f32,
    inv_g: f32,
}

impl ToneStep {
    fn from_adjust(a: &Adjust) -> Self {
        let gamma = a.gamma.clamp(0.1, 10.0);
        Self { b: a.brightness, scale: 1.0 + a.contrast, inv_g: 1.0 / gamma }
    }

    #[inline(always)]
    fn no_gamma(&self, c: f32) -> f32 {
        let c = c + self.b;
        ((c - 0.5) * self.scale + 0.5).clamp(0.0, 1.0)
    }

    #[inline(always)]
    fn with_gamma(&self, c: f32) -> f32 {
        self.no_gamma(c).powf(self.inv_g)
    }
}

/// One remaining adjustment after the first channel-mixing one, specialised by whether it has a
/// mix or a gamma power at all so the common paths never branch on or call them.
#[derive(Clone, Copy, Debug)]
enum RestStep {
    TonePlain(ToneStep),
    TonePower(ToneStep),
    FullPlain(ToneStep, MixStep),
    FullPower(ToneStep, MixStep),
}

impl RestStep {
    fn from_adjust(a: &Adjust) -> Self {
        let mix = MixStep::from_adjust(a);
        let has_mix = mix.has_temp || mix.has_sat;
        let gamma = a.gamma.clamp(0.1, 10.0);
        let has_gamma = gamma != 1.0;
        let tone = ToneStep::from_adjust(a);
        match (has_mix, has_gamma) {
            (false, false) => Self::TonePlain(tone),
            (false, true) => Self::TonePower(tone),
            (true, false) => Self::FullPlain(tone, mix),
            (true, true) => Self::FullPower(tone, mix),
        }
    }

    #[inline(always)]
    fn apply(&self, [r, g, b]: [f32; 3]) -> [f32; 3] {
        match *self {
            Self::TonePlain(t) => [t.no_gamma(r), t.no_gamma(g), t.no_gamma(b)],
            Self::TonePower(t) => [t.with_gamma(r), t.with_gamma(g), t.with_gamma(b)],
            Self::FullPlain(t, m) => m.mix([t.no_gamma(r), t.no_gamma(g), t.no_gamma(b)]),
            Self::FullPower(t, m) => m.mix([t.with_gamma(r), t.with_gamma(g), t.with_gamma(b)]),
        }
    }
}

/// Builds a per-level table, in parallel for large tables when more than one thread is going.
fn build_levels(levels: usize, f: impl Fn(usize) -> f32 + Sync) -> Vec<f32> {
    let mut out = vec![0.0f32; levels];
    if levels >= 4096 && rayon::current_num_threads() > 1 {
        out.par_chunks_mut(1024).enumerate().for_each(|(ci, chunk)| {
            let base = ci * 1024;
            for (j, slot) in chunk.iter_mut().enumerate() {
                *slot = f(base + j);
            }
        });
    } else {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = f(i);
        }
    }
    out
}

/// A chain of [`Adjust`]s prepared for integer channels of `N` levels (256 for 8-bit, 65536 for
/// 16-bit): exactly what folding [`Adjust::apply`] over `c / (N - 1)` gives. Every tone curve up to
/// and including the first adjustment that mixes channels is folded into one per-level table, so
/// its tone powers are never evaluated per pixel; the remaining adjustments run in specialised
/// steps. When no adjustment in the chain changes saturation or temperature, the channels never
/// mix and the whole chain is one table.
///
/// The screen preview and saving both map pixels through this, so what is shown is what is
/// saved.
pub struct ToneTable {
    /// Tone of every adjustment up to and including the first mixing one, per input level.
    pre: Vec<f32>,
    /// The first mixing adjustment's mix.
    first_mix: MixStep,
    /// The adjustments after the first mixing one.
    rest: Vec<RestStep>,
    /// The whole chain per channel, when it never mixes channels.
    direct: Option<Vec<u16>>,
    /// The same table as bytes when it was built for 256 levels.
    direct8: Option<[u8; 256]>,
    max: f32,
}

impl ToneTable {
    /// `None` for an empty chain (nothing to do). `levels` is 256 or 65536.
    pub fn new(adjusts: &[Adjust], levels: usize) -> Option<Self> {
        if adjusts.is_empty() {
            return None;
        }
        let max = (levels - 1) as f32;
        let mixing = adjusts.iter().position(|a| a.saturation != 0.0 || a.temperature != 0.0);
        let Some(first_mix) = mixing else {
            let pre = build_levels(levels, |i| adjusts.iter().fold(i as f32 / max, |c, a| a.tone(c)));
            let direct: Vec<u16> = pre.iter().map(|&c| (c * max).round() as u16).collect();
            let direct8 = (levels == 256).then(|| std::array::from_fn(|i| direct[i] as u8));
            return Some(Self {
                pre: Vec::new(),
                first_mix: MixStep::from_adjust(&adjusts[0]),
                rest: Vec::new(),
                direct: Some(direct),
                direct8,
                max,
            });
        };
        let pre = build_levels(levels, |i| adjusts[..=first_mix].iter().fold(i as f32 / max, |c, a| a.tone(c)));
        let rest: Vec<RestStep> = adjusts[first_mix + 1..].iter().map(RestStep::from_adjust).collect();
        Some(Self { pre, first_mix: MixStep::from_adjust(&adjusts[first_mix]), rest, direct: None, direct8: None, max })
    }

    #[inline(always)]
    fn rest_apply(&self, mut c: [f32; 3]) -> [f32; 3] {
        for step in &self.rest {
            c = step.apply(c);
        }
        c
    }

    /// Maps the colour channels of one pixel (each below the table's level count).
    #[inline]
    pub fn map(&self, rgb: [u16; 3]) -> [u16; 3] {
        if let Some(direct) = &self.direct {
            return rgb.map(|c| direct[c as usize]);
        }
        let pre = &self.pre;
        let toned = self.first_mix.mix([pre[rgb[0] as usize], pre[rgb[1] as usize], pre[rgb[2] as usize]]);
        let out = self.rest_apply(toned);
        let max = self.max;
        out.map(|c| (c * max).round() as u16)
    }

    /// [`Self::map`] for 8-bit channels (a table made with 256 levels).
    #[inline]
    pub fn map8(&self, rgb: [u8; 3]) -> [u8; 3] {
        if let Some(direct8) = &self.direct8 {
            return rgb.map(|c| direct8[c as usize]);
        }
        if let Some(direct) = &self.direct {
            return rgb.map(|c| direct[c as usize] as u8);
        }
        let pre = &self.pre;
        let toned = self.first_mix.mix([pre[rgb[0] as usize], pre[rgb[1] as usize], pre[rgb[2] as usize]]);
        let out = self.rest_apply(toned);
        let max = self.max;
        out.map(|c| ((c * max).round() as u16) as u8)
    }

    /// Applies the table to whole RGBA8 pixels in place.
    #[inline]
    pub fn apply_rgba8_slice(&self, pixels: &mut [[u8; 4]]) {
        if let Some(direct8) = &self.direct8 {
            for p in pixels.iter_mut() {
                p[0] = direct8[p[0] as usize];
                p[1] = direct8[p[1] as usize];
                p[2] = direct8[p[2] as usize];
            }
            return;
        }
        if let Some(direct) = &self.direct {
            for p in pixels.iter_mut() {
                p[0] = direct[p[0] as usize] as u8;
                p[1] = direct[p[1] as usize] as u8;
                p[2] = direct[p[2] as usize] as u8;
            }
            return;
        }
        let pre = &self.pre;
        let max = self.max;
        for p in pixels.iter_mut() {
            let toned = self.first_mix.mix([pre[p[0] as usize], pre[p[1] as usize], pre[p[2] as usize]]);
            let [r, g, b] = self.rest_apply(toned);
            p[0] = ((r * max).round() as u16) as u8;
            p[1] = ((g * max).round() as u16) as u8;
            p[2] = ((b * max).round() as u16) as u8;
        }
    }

    /// Applies the table from RGBA16 `src` pixels to RGBA16 `out` pixels.
    #[inline]
    pub fn apply_rgba16_slice(&self, src: &[[u16; 4]], out: &mut [[u16; 4]]) {
        if let Some(direct) = &self.direct {
            for (o, s) in out.iter_mut().zip(src) {
                *o = [direct[s[0] as usize], direct[s[1] as usize], direct[s[2] as usize], s[3]];
            }
            return;
        }
        let pre = &self.pre;
        let max = self.max;
        for (o, s) in out.iter_mut().zip(src) {
            let toned = self.first_mix.mix([pre[s[0] as usize], pre[s[1] as usize], pre[s[2] as usize]]);
            let [r, g, b] = self.rest_apply(toned);
            *o = [(r * max).round() as u16, (g * max).round() as u16, (b * max).round() as u16, s[3]];
        }
    }
}

/// Which pixel effect a canvas brush stroke applies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BrushKind {
    /// Pixelates covered pixels onto an image-aligned `block × block` grid.
    Mosaic { block: u32 },
    /// Softly blurs covered pixels (for hiding text or faces).
    Blur { radius: f32 },
    /// Erases alpha to transparent (touching up cutouts).
    Erase,
    /// Restores pixels and alpha from before background removal / erasing.
    Restore,
}

/// One continuous brush drag in the coordinates of the image as shown at that point in the stack.
#[derive(Clone, Debug, PartialEq)]
pub struct BrushStroke {
    pub kind: BrushKind,
    /// Brush radius in image pixels.
    pub radius: f32,
    /// Edge hardness in `0.0..=1.0` (1.0 = sharp edge, 0.0 = soft radial falloff).
    pub hardness: f32,
    /// Polyline waypoints in image pixels (at least one point).
    pub points: Vec<(f32, f32)>,
}

/// One edit. Geometry is in the coordinates of the image as it looks *at that point* in the
/// stack (after the edits before it).
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// A rotation or flip, expressed as the orientation transform it applies.
    Orient(Orientation),
    Crop(Rect),
    Resize {
        width: u32,
        height: u32,
    },
    Adjust(Adjust),
    /// Arbitrary-angle straighten / rotation in degrees (positive = clockwise).
    RotateFree {
        degrees: f32,
        /// When true, crops to the largest inscribed rectangle with no transparent corners.
        auto_crop: bool,
    },
    /// Trims transparent borders where `alpha <= threshold`.
    TrimAlpha {
        threshold: u8,
    },
    /// Unsharp mask sharpening (`amount` in `0.0..=2.0`).
    Sharpen {
        amount: f32,
    },
    /// Separable Gaussian blur (`radius` in `0.5..=25.0` px).
    Blur {
        radius: f32,
    },
    /// Pure-Rust border-seeded background removal ("cutout") with anti-aliased edge feathering.
    RemoveBgBorder {
        /// Perceptual colour tolerance `1..=100`.
        tolerance: u8,
        /// Edge feathering width in pixels `0..=10`.
        feather: u8,
        /// Remove background colour halo on semi-transparent boundary pixels.
        decontaminate: bool,
    },
    /// Pure-Rust magic-wand background/colour removal seeded at `(x, y)` in image pixels.
    MagicWandErase {
        x: u32,
        y: u32,
        tolerance: u8,
        contiguous: bool,
        feather: u8,
        decontaminate: bool,
    },
    /// A freehand brush stroke (mosaic, blur, transparent erase, or restore).
    Brush(Arc<BrushStroke>),
}

impl Op {
    pub fn rotate_cw() -> Op {
        Op::Orient(Orientation::Rotate90)
    }
    pub fn rotate_ccw() -> Op {
        Op::Orient(Orientation::Rotate270)
    }
    pub fn flip_h() -> Op {
        Op::Orient(Orientation::FlipH)
    }
    pub fn flip_v() -> Op {
        Op::Orient(Orientation::FlipV)
    }

    /// Only rotations and flips: such an edit can be saved losslessly by changing a JPEG's EXIF
    /// orientation instead of re-encoding.
    pub fn is_orientation(&self) -> bool {
        matches!(self, Op::Orient(_))
    }

    /// Whether this operation requires materializing pixels rather than reducing to a pure
    /// [`crate::Geometry`] UV transform + tone table.
    pub fn needs_pixels(&self) -> bool {
        !matches!(self, Op::Orient(_) | Op::Crop(_) | Op::Resize { .. } | Op::Adjust(_))
    }
}

/// Whether any op in `ops` requires materialized pixel processing.
pub fn has_pixel_ops(ops: &[Op]) -> bool {
    ops.iter().any(Op::needs_pixels)
}

/// Whether `ops` can leave transparent pixels in an image that had none: background removal,
/// the eraser brush, and a free rotation that keeps its empty corners.
pub fn may_add_transparency(ops: &[Op]) -> bool {
    ops.iter().any(|op| match op {
        Op::RemoveBgBorder { .. } | Op::MagicWandErase { .. } => true,
        Op::RotateFree { auto_crop, .. } => !auto_crop,
        Op::Brush(stroke) => stroke.kind == BrushKind::Erase,
        _ => false,
    })
}

/// The edits made to one image, with undo/redo.
#[derive(Clone, Debug, Default)]
pub struct EditStack {
    ops: Vec<Op>,
    /// Number of ops in effect; the rest are redoable.
    cursor: usize,
}

impl EditStack {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an edit, discarding anything that could have been redone.
    pub fn push(&mut self, op: Op) {
        self.ops.truncate(self.cursor);
        self.ops.push(op);
        self.cursor += 1;
    }

    /// Replaces the newest edit in effect when `same_kind` says it is the same kind (a slider
    /// still being dragged, or picked up again after an undo brought its edit back to the top),
    /// so one undo reverts the whole drag; otherwise pushes. Either way what could have been
    /// redone is discarded.
    pub fn push_or_replace(&mut self, op: Op, same_kind: impl Fn(&Op) -> bool) {
        if self.cursor > 0 && same_kind(&self.ops[self.cursor - 1]) {
            self.ops.truncate(self.cursor);
            self.ops[self.cursor - 1] = op;
        } else {
            self.push(op);
        }
    }

    /// The newest edit in effect: the one [`Self::push_or_replace`] would replace.
    pub fn newest(&self) -> Option<&Op> {
        self.active().last()
    }

    /// Takes the newest edit in effect back out when `same_kind` says it is the kind meant (a
    /// slider returned to neutral: the edit it was dragging is no edit any more). Returns
    /// whether there was one; what could have been redone is discarded with it.
    pub fn drop_newest(&mut self, same_kind: impl Fn(&Op) -> bool) -> bool {
        if self.cursor == 0 || !same_kind(&self.ops[self.cursor - 1]) {
            return false;
        }
        self.cursor -= 1;
        self.ops.truncate(self.cursor);
        true
    }

    pub fn undo(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.cursor == self.ops.len() {
            return false;
        }
        self.cursor += 1;
        true
    }

    /// The edits in effect, oldest first.
    pub fn active(&self) -> &[Op] {
        &self.ops[..self.cursor]
    }

    pub fn is_empty(&self) -> bool {
        self.cursor == 0
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor < self.ops.len()
    }

    pub fn clear(&mut self) {
        self.ops.clear();
        self.cursor = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_redo_and_branching() {
        let mut s = EditStack::new();
        assert!(!s.undo());
        s.push(Op::rotate_cw());
        s.push(Op::flip_h());
        assert_eq!(s.active().len(), 2);
        assert!(s.undo());
        assert_eq!(s.active(), &[Op::rotate_cw()]);
        assert!(s.can_redo());
        assert!(s.redo());
        assert_eq!(s.active().len(), 2);
        assert!(!s.redo());
        s.undo();
        // a new edit after undo drops the redo branch
        s.push(Op::flip_v());
        assert_eq!(s.active(), &[Op::rotate_cw(), Op::flip_v()]);
        assert!(!s.can_redo());
    }

    #[test]
    fn slider_drags_collapse_into_one_edit() {
        let is_adjust = |o: &Op| matches!(o, Op::Adjust(_));
        let mut s = EditStack::new();
        s.push(Op::rotate_cw());
        for b in [0.1, 0.2, 0.3] {
            s.push_or_replace(Op::Adjust(Adjust { brightness: b, ..Default::default() }), is_adjust);
        }
        assert_eq!(s.active().len(), 2);
        assert_eq!(s.active()[1], Op::Adjust(Adjust { brightness: 0.3, ..Default::default() }));
        s.undo();
        assert_eq!(s.active(), &[Op::rotate_cw()], "one undo reverts the whole drag");
        // after an undo the redo branch is not overwritten in place
        s.push_or_replace(Op::Adjust(Adjust::default()), is_adjust);
        assert_eq!(s.active().len(), 2);
        assert!(!s.can_redo());
    }

    /// An undo that brings an adjustment back to the top hands it back to the sliders: moving
    /// one changes that adjustment instead of stacking a second one on it.
    #[test]
    fn a_slider_picks_its_adjustment_up_again_after_an_undo() {
        let is_adjust = |o: &Op| matches!(o, Op::Adjust(_));
        let bright = |b| Op::Adjust(Adjust { brightness: b, ..Default::default() });
        let mut s = EditStack::new();
        s.push_or_replace(bright(0.2), is_adjust);
        s.push(Op::flip_h());
        assert_eq!(s.newest(), Some(&Op::flip_h()));
        s.undo();
        assert_eq!(s.newest(), Some(&bright(0.2)));
        s.push_or_replace(bright(0.3), is_adjust);
        assert_eq!(s.active(), &[bright(0.3)], "replaced, not stacked");
        assert!(!s.can_redo(), "the flip that was undone is gone");
        // under another edit the adjustment is finished: the next one goes on top
        s.push(Op::flip_h());
        s.push_or_replace(bright(0.1), is_adjust);
        assert_eq!(s.active(), &[bright(0.3), Op::flip_h(), bright(0.1)]);
        assert_eq!(EditStack::new().newest(), None);
    }

    #[test]
    fn a_slider_back_at_neutral_takes_its_edit_out() {
        let is_blur = |o: &Op| matches!(o, Op::Blur { .. });
        let mut s = EditStack::new();
        assert!(!s.drop_newest(is_blur));
        s.push(Op::flip_h());
        s.push_or_replace(Op::Blur { radius: 2.0 }, is_blur);
        s.push_or_replace(Op::Blur { radius: 4.0 }, is_blur);
        assert_eq!(s.active().len(), 2);
        assert!(s.drop_newest(is_blur));
        assert_eq!(s.active(), &[Op::flip_h()]);
        assert!(!s.can_redo(), "nothing of the drag is left to redo");
        // another kind of edit on top is not this slider's to take out
        assert!(!s.drop_newest(is_blur));
        assert_eq!(s.active(), &[Op::flip_h()]);
    }

    #[test]
    fn adjust_identity_and_extremes() {
        let id = Adjust::default();
        assert!(id.is_identity());
        let c = [0.2, 0.5, 0.9];
        let out = id.apply(c);
        for i in 0..3 {
            assert!((out[i] - c[i]).abs() < 1e-6);
        }
        let grey = Adjust { saturation: -1.0, ..Default::default() }.apply([1.0, 0.0, 0.0]);
        assert!((grey[0] - grey[1]).abs() < 1e-6 && (grey[1] - grey[2]).abs() < 1e-6, "{grey:?}");
        let bright = Adjust { brightness: 1.0, ..Default::default() }.apply([0.3, 0.3, 0.3]);
        assert_eq!(bright, [1.0, 1.0, 1.0]);
        let flat = Adjust { contrast: -1.0, ..Default::default() }.apply([0.0, 0.25, 1.0]);
        assert!(flat.iter().all(|v| (v - 0.5).abs() < 1e-6), "{flat:?}");
    }

    /// The plain per-pixel arithmetic the table stands for.
    fn reference(adjusts: &[Adjust], rgb: [u16; 3], max: f32) -> [u16; 3] {
        let c = adjusts.iter().fold(rgb.map(|c| c as f32 / max), |c, a| a.apply(c));
        c.map(|c| (c * max).round() as u16)
    }

    #[test]
    fn tone_tables_give_exactly_the_per_pixel_result() {
        let chains: Vec<Vec<Adjust>> = vec![
            vec![Adjust { brightness: 0.1, contrast: 0.2, gamma: 1.3, saturation: 0.2, temperature: 0.15 }],
            vec![Adjust { brightness: -0.2, contrast: 0.5, gamma: 0.6, ..Default::default() }],
            vec![Adjust { gamma: 2.2, ..Default::default() }, Adjust { contrast: -0.3, ..Default::default() }],
            vec![
                Adjust { saturation: -1.0, ..Default::default() },
                Adjust { brightness: 0.3, gamma: 1.7, saturation: 0.8, ..Default::default() },
            ],
            vec![Adjust::default()],
        ];
        for chain in &chains {
            let t8 = ToneTable::new(chain, 256).unwrap();
            for v in 0..=255u16 {
                // every level on each channel, against two different other channels
                for rgb in [[v, 0, 255], [128, v, 37], [200, 90, v]] {
                    assert_eq!(t8.map(rgb), reference(chain, rgb, 255.0), "{chain:?} {rgb:?}");
                }
            }
            let t16 = ToneTable::new(chain, 65536).unwrap();
            for v in (0..=65535u16).step_by(97).chain([65535]) {
                let rgb = [v, 30000, 65535 - v];
                assert_eq!(t16.map(rgb), reference(chain, rgb, 65535.0), "{chain:?} {rgb:?}");
            }
        }
        assert!(ToneTable::new(&[], 256).is_none());
    }

    #[test]
    fn the_identity_keeps_every_level() {
        for levels in [256, 65536] {
            let t = ToneTable::new(&[Adjust::default()], levels).unwrap();
            for v in (0..levels as u32).step_by(7).chain([levels as u32 - 1]) {
                let v = v as u16;
                assert_eq!(t.map([v, v / 2, v / 3]), [v, v / 2, v / 3]);
            }
        }
    }

    /// Every specialised path (folded first mixing tone curve, preclassified rest steps,
    /// parallel 16-bit table build, and slice loops) must match the plain per-pixel arithmetic
    /// bit for bit, including extreme values and odd channel combinations.
    #[test]
    fn tone_table_specialised_paths_are_bit_exact() {
        let tone = |b: f32, c: f32, g: f32| Adjust { brightness: b, contrast: c, gamma: g, ..Default::default() };
        let chains: Vec<Vec<Adjust>> = vec![
            vec![Adjust::default()],
            vec![Adjust { brightness: -0.35, contrast: 0.75, gamma: 0.1, saturation: 0.6, temperature: -0.8 }],
            vec![Adjust { gamma: 5.0, saturation: -1.0, ..Default::default() }],
            vec![
                tone(0.2, -0.4, 1.8),
                Adjust { saturation: 0.45, ..Default::default() },
                tone(-0.1, 0.6, 0.5),
                Adjust { temperature: 0.9, ..Default::default() },
            ],
            vec![tone(0.1, 0.0, 0.7), tone(-0.05, 0.2, 1.4), tone(0.0, -0.3, 2.2)],
            vec![
                Adjust { saturation: 1.0, temperature: 1.0, ..Default::default() },
                Adjust { saturation: -1.0, temperature: -1.0, ..Default::default() },
            ],
            (0..12)
                .map(|i| Adjust {
                    brightness: (i % 5) as f32 * 0.03 - 0.05,
                    contrast: (i % 3) as f32 * 0.1,
                    gamma: if i % 2 == 0 { 1.25 } else { 0.8 },
                    ..Default::default()
                })
                .collect(),
        ];
        for chain in &chains {
            let t8 = ToneTable::new(chain, 256).unwrap();
            let t16 = ToneTable::new(chain, 65536).unwrap();
            for v in [0u16, 1, 2, 63, 64, 127, 128, 129, 254, 255] {
                for rgb in [[v, 0, 255], [128, v, 37], [200, 90, v], [v, v, v]] {
                    let want = reference(chain, rgb, 255.0);
                    assert_eq!(t8.map(rgb), want, "{chain:?} {rgb:?}");
                    assert_eq!(
                        t8.map8([rgb[0] as u8, rgb[1] as u8, rgb[2] as u8]),
                        [want[0] as u8, want[1] as u8, want[2] as u8],
                        "{chain:?} {rgb:?}"
                    );
                }
            }
            for v in [0u16, 1, 127, 32767, 32768, 65534, 65535] {
                for rgb in [[v, 0, 65535], [30000, v, 37], [65535 - v, v / 2, v]] {
                    assert_eq!(t16.map(rgb), reference(chain, rgb, 65535.0), "{chain:?} {rgb:?}");
                }
            }
            let mut px8: Vec<[u8; 4]> = (0..4096)
                .map(|i| [(i * 37 % 256) as u8, (i * 91 % 256) as u8, (i / 7 % 256) as u8, (i * 13 % 256) as u8])
                .collect();
            for v in [0u8, 1, 127, 128, 254, 255] {
                px8.push([v, 255 - v, v / 2, 7]);
            }
            let orig8 = px8.clone();
            t8.apply_rgba8_slice(&mut px8);
            for (got, src) in px8.iter().zip(&orig8) {
                let want = reference(chain, [src[0] as u16, src[1] as u16, src[2] as u16], 255.0);
                assert_eq!(*got, [want[0] as u8, want[1] as u8, want[2] as u8, src[3]], "{chain:?} {src:?}");
            }
            let src16: Vec<[u16; 4]> = (0..2048)
                .map(|i| {
                    let v = i as u32;
                    [
                        (v * 7919 % 65536) as u16,
                        (v * 104729 % 65536) as u16,
                        (v * 37 % 65536) as u16,
                        (v * 13 % 65536) as u16,
                    ]
                })
                .chain([[0, 65535, 1, 9], [65535, 0, 32768, 10], [127, 128, 65534, 11]])
                .collect();
            let mut out16 = vec![[0u16; 4]; src16.len()];
            t16.apply_rgba16_slice(&src16, &mut out16);
            for (got, src) in out16.iter().zip(&src16) {
                let want = reference(chain, [src[0], src[1], src[2]], 65535.0);
                assert_eq!(*got, [want[0], want[1], want[2], src[3]], "{chain:?} {src:?}");
            }
        }
        assert!(ToneTable::new(&[], 256).is_none());
        assert!(ToneTable::new(&[], 65536).is_none());
    }
}
