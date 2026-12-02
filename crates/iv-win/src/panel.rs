//! The edit panel's state and the actions it reports; the window itself lives in `win::panel`.
//! The panel only reports what the user did; the app applies it.

use iv_ops::{Adjust, BrushKind, Op};

use crate::edit::AspectPreset;

/// Active interactive mouse tool on the main image canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CanvasTool {
    /// Normal pan/zoom viewing (Shift+drag still starts a quick crop selection).
    #[default]
    Pan,
    /// Interactive crop box with 8 handles, move, rule-of-thirds grid, and aspect-ratio lock.
    Crop,
    /// Click any pixel to erase its connected (or global) colour region with feathered edges.
    MagicWand,
    /// Drag on the canvas to apply mosaic, blur, transparent erase, or restore strokes.
    Brush,
}

/// Which brush effect is selected in the Brush tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BrushTool {
    #[default]
    Mosaic,
    Blur,
    Erase,
    Restore,
}

impl BrushTool {
    pub const ALL: [BrushTool; 4] = [BrushTool::Mosaic, BrushTool::Blur, BrushTool::Erase, BrushTool::Restore];

    /// Converts the UI brush tool + strength slider (`4..=48`) into an [`iv_ops::BrushKind`] and
    /// edge hardness (`0.0..=1.0`). Mosaic blocks and the blur are sized as seen on screen, like
    /// the brush itself: `scale` is how many image pixels one screen pixel covers at the zoom
    /// the stroke is painted at, so a mosaic hides as much on a large photo fitted to the window
    /// as on a small one at 100 %.
    pub fn to_op(self, strength: u32, scale: f32) -> (BrushKind, f32) {
        let strength = strength.clamp(4, 48) as f32;
        match self {
            BrushTool::Mosaic => (BrushKind::Mosaic { block: ((strength * scale).round() as u32).clamp(2, 128) }, 0.95),
            BrushTool::Blur => (BrushKind::Blur { radius: (strength * 0.45 * scale).clamp(1.0, 25.0) }, 0.35),
            BrushTool::Erase | BrushTool::Restore => {
                let kind = if self == BrushTool::Erase { BrushKind::Erase } else { BrushKind::Restore };
                (kind, (strength / 48.0).clamp(0.15, 0.95))
            }
        }
    }

    /// The brush radius in image pixels for a size of `radius` on screen (see [`Self::to_op`]
    /// for `scale`), within what a stroke can have.
    pub fn radius(radius: u32, scale: f32) -> f32 {
        (radius as f32 * scale).clamp(1.0, 400.0)
    }
}

pub struct PanelState {
    pub open: bool,
    /// Active tab index (`0` Basic·Crop, `1` Tone·Filter, `2` Cutout, `3` Brush).
    pub tab: usize,
    /// Active canvas mouse tool.
    pub tool: CanvasTool,
    /// Aspect ratio lock used by Crop mode.
    pub aspect: AspectPreset,
    /// Arbitrary-angle straighten slider (`-45.0..=45.0` degrees); mirrors the newest edit when
    /// that is a free rotation, else 0. Like the tone sliders, moving it is the edit: the image
    /// follows, and one undo takes the whole drag back.
    pub straighten_deg: f32,
    /// Crop out transparent corners after arbitrary-angle rotation.
    pub straighten_auto_crop: bool,
    /// Slider values; mirrors the newest adjustment edit.
    pub adjust: Adjust,
    /// Unsharp mask strength (`0.0..=2.0`); mirrors the newest edit when that is a sharpening.
    pub sharpen_amount: f32,
    /// Gaussian blur radius (`0.0..=25.0` px); mirrors the newest edit when that is a blur.
    pub blur_radius: f32,
    /// Cutout perceptual colour tolerance (`1..=100`).
    pub cutout_tolerance: u8,
    /// Cutout anti-aliased edge feathering (`0..=10` px).
    pub cutout_feather: u8,
    /// Magic wand flood-fill contiguous region only (`false` = global colour match).
    pub cutout_contiguous: bool,
    /// Remove background colour halo on semi-transparent cutout edges.
    pub cutout_decontaminate: bool,
    /// Selected canvas brush tool.
    pub brush_tool: BrushTool,
    /// Brush radius as seen on screen, in 96-DPI pixels (`4..=120`): the same ring under the
    /// pointer at any zoom, so zooming in paints finer.
    pub brush_radius: u32,
    /// Mosaic block size and blur strength (as seen on screen) or eraser hardness (`4..=48`).
    pub brush_strength: u32,
    /// When true, the main viewport previews the unedited original image for before/after comparison.
    pub compare_original: bool,
    /// Resize fields; (0, 0) until an image size is known.
    pub resize: (u32, u32),
    pub keep_aspect: bool,
    /// JPEG / WebP / AVIF quality used by Save and Save As.
    pub quality: u8,
}

impl Default for PanelState {
    fn default() -> Self {
        Self {
            open: false,
            tab: 0,
            tool: CanvasTool::Pan,
            aspect: AspectPreset::Free,
            straighten_deg: 0.0,
            straighten_auto_crop: true,
            adjust: Adjust::default(),
            sharpen_amount: 0.0,
            blur_radius: 0.0,
            cutout_tolerance: 18,
            cutout_feather: 2,
            cutout_contiguous: true,
            cutout_decontaminate: true,
            brush_tool: BrushTool::Mosaic,
            brush_radius: 28,
            brush_strength: 16,
            compare_original: false,
            resize: (0, 0),
            keep_aspect: true,
            quality: 90,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PanelAction {
    /// Active tab changed (`0..4`).
    SetTab(usize),
    /// Toggle or switch the active canvas mouse tool.
    SetTool(CanvasTool),
    /// Crop aspect-ratio preset changed.
    SetAspect(AspectPreset),
    /// Apply the active crop selection.
    CropApply,
    /// Cancel crop mode and clear the selection.
    CropCancel,
    /// Trim transparent margins around the image.
    TrimAlpha,
    /// The straighten slider moved (`-45.0..=45.0`, 0 for none) or its corner cropping was
    /// switched: replace the rotation being dragged.
    Straighten {
        degrees: f32,
        auto_crop: bool,
    },
    /// The sliders moved: replace the adjustment being dragged.
    Adjust(Adjust),
    /// Compute and apply automatic tone balance from the image histogram.
    AutoEnhance,
    /// The sharpen slider moved (`0.0..=2.0`, 0 for none): replace the sharpening being dragged.
    Sharpen(f32),
    /// The blur slider moved (`0.0..=25.0` px, 0 for none): replace the blur being dragged.
    Blur(f32),
    /// One-click border-seeded background removal.
    RemoveBgBorder,
    CutoutTolerance(u8),
    CutoutFeather(u8),
    CutoutContiguous(bool),
    CutoutDecontaminate(bool),
    BrushTool(BrushTool),
    BrushRadius(u32),
    BrushStrength(u32),
    /// Toggle before/after original image comparison.
    CompareOriginal(bool),
    Edit(Op),
    Undo,
    Redo,
    Save,
    SaveAs,
    /// The save quality slider moved.
    Quality(u8),
    /// The user typed a width or height into the resize fields.
    ResizeWidth(u32),
    ResizeHeight(u32),
    /// Resize fields to half the current size.
    ResizeHalf,
    /// Resize the image to the size in the fields.
    ResizeApply,
    KeepAspect(bool),
    /// The panel was closed with its close button or Esc.
    Closed,
}

/// What the panel needs to know about the current image.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelContext {
    /// Size of the edited image, if one is shown.
    pub size: Option<(u32, u32)>,
    pub has_selection: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub edited: bool,
    /// The edited image may have transparent pixels: there may be a margin of them to trim.
    pub transparent: bool,
}

/// Keeps the resize fields consistent: changing one side with "keep aspect" follows with the
/// other, from the current image's aspect ratio.
pub fn follow_aspect(changed_width: bool, value: (u32, u32), image: (u32, u32)) -> (u32, u32) {
    let (iw, ih) = (image.0.max(1) as f64, image.1.max(1) as f64);
    if changed_width {
        (value.0.max(1), ((value.0 as f64 * ih / iw).round() as u32).max(1))
    } else {
        (((value.1 as f64 * iw / ih).round() as u32).max(1), value.1.max(1))
    }
}

/// The value of a resize field as typed: 1..=65535, or 0 for empty, zero or out of range text
/// (which disables Apply rather than leaving the last valid number in effect).
pub fn field_value(text: &str) -> u32 {
    text.trim().parse::<u32>().ok().filter(|v| (1..=65535).contains(v)).unwrap_or(0)
}

/// The resize fields after the user typed `value` into the width (or height) field. With "keep
/// aspect", a valid value moves the other side too; 0 (an empty or invalid field) leaves the other
/// side alone, so a field being retyped does not reshape the one beside it.
pub fn typed_resize(
    current: (u32, u32),
    keep_aspect: bool,
    image: Option<(u32, u32)>,
    width_changed: bool,
    value: u32,
) -> (u32, u32) {
    match (keep_aspect && value > 0, image, width_changed) {
        (true, Some(size), true) => follow_aspect(true, (value, current.1), size),
        (true, Some(size), false) => follow_aspect(false, (current.0, value), size),
        (_, _, true) => (value, current.1),
        (_, _, false) => (current.0, value),
    }
}

/// Whether Apply would change anything: both fields valid and different from the image.
pub fn can_apply(resize: (u32, u32), image: Option<(u32, u32)>) -> bool {
    image.is_some() && image != Some(resize) && resize.0 > 0 && resize.1 > 0
}

/// Trackbar position (−100..=100) ↔ gamma (0.2..=5, logarithmic so 0 is 1.0).
pub fn gamma_from_position(pos: i32) -> f32 {
    5f32.powf(pos.clamp(-100, 100) as f32 / 100.0)
}

pub fn gamma_to_position(gamma: f32) -> i32 {
    (gamma.clamp(0.2, 5.0).ln() / 5f32.ln() * 100.0).round() as i32
}

/// Trackbar position (−100..=100) ↔ a −1..=1 adjustment.
pub fn unit_from_position(pos: i32) -> f32 {
    pos.clamp(-100, 100) as f32 / 100.0
}

pub fn unit_to_position(v: f32) -> i32 {
    (v.clamp(-1.0, 1.0) * 100.0).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_follows_the_edited_side() {
        assert_eq!(follow_aspect(true, (1920, 999), (3840, 2400)), (1920, 1200));
        assert_eq!(follow_aspect(false, (1, 600), (3840, 2400)), (960, 600));
        assert_eq!(follow_aspect(true, (0, 0), (10, 10)), (1, 1));
    }

    #[test]
    fn clearing_a_resize_field_disables_apply_and_keeps_the_other_side() {
        let image = Some((3840, 2400));
        let mut r = (1920, 1200);
        assert!(can_apply(r, image));
        // the user empties the width field: width 0, height untouched, Apply off
        r = typed_resize(r, true, image, true, field_value(""));
        assert_eq!(r, (0, 1200));
        assert!(!can_apply(r, image));
        // "0" and "70000" count as invalid too
        assert_eq!(field_value(" 0 "), 0);
        assert_eq!(field_value("70000"), 0);
        assert_eq!(typed_resize((0, 1200), true, image, false, field_value("abc")), (0, 0));
        // typing a valid width again follows the aspect ratio
        r = typed_resize((0, 1200), true, image, true, field_value("960"));
        assert_eq!(r, (960, 600));
        assert!(can_apply(r, image));
        // without keep-aspect only the typed side changes
        assert_eq!(typed_resize((960, 600), false, image, false, 1000), (960, 1000));
        assert!(!can_apply((3840, 2400), image), "same size: nothing to do");
        assert!(!can_apply((10, 10), None), "no image");
    }

    #[test]
    fn brushes_are_sized_as_seen_on_screen() {
        // at 100 % the sliders are image pixels
        assert_eq!(BrushTool::Mosaic.to_op(16, 1.0), (BrushKind::Mosaic { block: 16 }, 0.95));
        assert_eq!(BrushTool::radius(28, 1.0), 28.0);
        // a large photo fitted at 20 %: five image pixels per screen pixel
        assert_eq!(BrushTool::Mosaic.to_op(16, 5.0).0, BrushKind::Mosaic { block: 80 });
        assert_eq!(BrushTool::radius(28, 5.0), 140.0);
        let (BrushKind::Blur { radius }, _) = BrushTool::Blur.to_op(16, 2.0) else { panic!() };
        assert!((radius - 14.4).abs() < 1e-4, "{radius}");
        // zoomed in to 400 %: finer, within what a stroke can have
        assert_eq!(BrushTool::Mosaic.to_op(4, 0.25).0, BrushKind::Mosaic { block: 2 });
        assert_eq!(BrushTool::radius(4, 0.1), 1.0);
        assert_eq!(BrushTool::radius(120, 10.0), 400.0);
        assert_eq!(BrushTool::Mosaic.to_op(48, 10.0).0, BrushKind::Mosaic { block: 128 });
        // the eraser's slider is its edge, whatever the zoom
        assert_eq!(BrushTool::Erase.to_op(48, 7.0), (BrushKind::Erase, 0.95));
        assert_eq!(BrushTool::Restore.to_op(4, 0.3).0, BrushKind::Restore);
    }

    #[test]
    fn slider_positions_round_trip() {
        assert_eq!(gamma_from_position(0), 1.0);
        assert!((gamma_from_position(100) - 5.0).abs() < 1e-5);
        assert!((gamma_from_position(-100) - 0.2).abs() < 1e-5);
        for pos in [-100, -37, 0, 12, 100] {
            assert_eq!(gamma_to_position(gamma_from_position(pos)), pos);
            assert_eq!(unit_to_position(unit_from_position(pos)), pos);
        }
        assert_eq!(unit_from_position(250), 1.0, "clamped");
    }
}
