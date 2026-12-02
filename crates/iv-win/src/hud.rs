//! Floating Acrylic-style HUD drawn directly onto the CPU frame (`Frame`).
//!
//! Zero GPU driver overhead: only the small bounding boxes of the floating capsule and side
//! navigation arrows are blurred (two-pass separable box blur for a frosted-glass backdrop),
//! tinted lightly enough with WinUI 3 Acrylic colours (dark or light, following the theme) that
//! the image shows through, edged with a hairline border and top highlight and anti-aliased
//! through signed distance fields. The status text is blended in linear light. Any pixel
//! touched clears the frame's HDR layer so the HUD stays legible above HDR highlights as well.

use std::sync::OnceLock;

use crate::raster::{Frame, Label};

/// Interactive buttons exposed by the floating HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HudAction {
    Prev,
    Next,
    RotateCw,
    ToggleFit,
    ToggleEditPanel,
    /// The image info window (AI generation data, EXIF).
    ToggleMetadata,
    Settings,
}

/// Axis-aligned rectangle in physical client pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HudRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HudRect {
    pub fn contains(self, px: f64, py: f64) -> bool {
        let x0 = f64::from(self.x);
        let y0 = f64::from(self.y);
        px >= x0 && px < x0 + f64::from(self.w) && py >= y0 && py < y0 + f64::from(self.h)
    }

    pub fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Whether `(px, py)` is on the disc inscribed in the rectangle: the round side arrows are
    /// hit where they are drawn, not in the corners of their box.
    pub fn disc_contains(self, px: f64, py: f64) -> bool {
        let r = f64::from(self.w.min(self.h)) / 2.0;
        let (dx, dy) =
            (px - (f64::from(self.x) + f64::from(self.w) / 2.0), py - (f64::from(self.y) + f64::from(self.h) / 2.0));
        r > 0.0 && dx * dx + dy * dy <= r * r
    }
}

/// Computed positions of the floating HUD elements for the current viewport and DPI.
#[derive(Clone, Debug, Default)]
pub struct HudLayout {
    pub capsule: HudRect,
    pub label_pos: (i32, i32),
    pub hdr_badge: Option<HudRect>,
    pub sep_x: i32,
    pub buttons: Vec<(HudAction, HudRect)>,
    pub prev_arrow: Option<HudRect>,
    pub next_arrow: Option<HudRect>,
}

impl HudLayout {
    /// Returns the interactive button under `(x, y)`, if any.
    pub fn hit_test(&self, x: f64, y: f64) -> Option<HudAction> {
        if let Some(r) = self.prev_arrow
            && r.disc_contains(x, y)
        {
            return Some(HudAction::Prev);
        }
        if let Some(r) = self.next_arrow
            && r.disc_contains(x, y)
        {
            return Some(HudAction::Next);
        }
        for &(action, r) in &self.buttons {
            if r.contains(x, y) {
                return Some(action);
            }
        }
        None
    }

    /// Whether `(x, y)` lies anywhere on the capsule or navigation arrows (keeps the HUD visible
    /// and prevents starting an accidental image pan).
    pub fn hits_any(&self, x: f64, y: f64) -> bool {
        (!self.capsule.is_empty() && self.capsule.contains(x, y))
            || self.prev_arrow.is_some_and(|r| r.disc_contains(x, y))
            || self.next_arrow.is_some_and(|r| r.disc_contains(x, y))
    }
}

/// Inputs that describe what the HUD shows in the current frame.
pub struct HudInput<'a> {
    pub viewport: (u32, u32),
    pub dpi: u32,
    pub label: Option<&'a Label>,
    pub hdr_active: bool,
    pub can_navigate: bool,
    pub is_fitted: bool,
    pub hovered: Option<HudAction>,
    pub pressed: Option<HudAction>,
    /// Dark Acrylic (light text and icons on smoky glass) or light Acrylic (dark text and icons
    /// on frosted white glass), as the theme in use.
    pub dark: bool,
}

/// The frame of one glass surface: its 1 px edge (colour and opacity, plus more opacity
/// towards the top: top-lit), a white highlight just inside the top edge (a specular rim, its
/// opacity) and how dark its drop shadow gets at its strongest (0..=255).
#[derive(Clone, Copy)]
struct Rim {
    edge: ([u8; 3], f32, f32),
    highlight: f32,
    shadow: f32,
}

/// The colours of one Acrylic look. A tint is a colour with its opacity (0..=255) over the
/// blurred backdrop.
struct Style {
    /// The side arrows at rest, hovered and pressed: faint until pointed at.
    arrow: [([u8; 3], u32); 3],
    arrow_rim: Rim,
    capsule: ([u8; 3], u32),
    capsule_rim: Rim,
    text: [u8; 3],
    icon: [u8; 3],
    icon_hot: [u8; 3],
    hover_fill: ([u8; 3], u32),
    /// A button held down: the accent of the look (`win::theme`'s), nearly opaque so it stays
    /// the accent over any image.
    pressed_fill: ([u8; 3], u32),
    /// The icon on the pressed fill: the palette's `on_accent`.
    icon_pressed: [u8; 3],
    separator: ([u8; 3], u32),
    /// The "HDR" pill and its letters: the text colour of the look with the glass colour of the
    /// other one on it. Neutral, so it is never taken for the accent.
    badge: ([u8; 3], [u8; 3]),
}

/// WinUI 3 dark Acrylic: translucent smoky glass (under half opaque, the image shows through
/// the blur), white text and icons, a faint top-lit white hairline.
const DARK_STYLE: Style = Style {
    arrow: [([20, 20, 24], 64), ([28, 28, 34], 128), ([36, 36, 44], 168)],
    arrow_rim: Rim { edge: ([255, 255, 255], 14.0, 14.0), highlight: 0.0, shadow: 18.0 },
    capsule: ([20, 20, 24], 118),
    capsule_rim: Rim { edge: ([255, 255, 255], 22.0, 26.0), highlight: 0.0, shadow: 52.0 },
    text: [246, 246, 250],
    icon: [232, 232, 238],
    icon_hot: [255, 255, 255],
    hover_fill: ([255, 255, 255], 36),
    pressed_fill: ([235, 149, 80], 235),
    icon_pressed: [0, 0, 0],
    separator: ([255, 255, 255], 38),
    badge: ([246, 246, 250], [20, 20, 24]),
};

/// WinUI 3 light Acrylic: translucent frosted white glass (about half opaque), a very faint dark
/// hairline with a soft white top highlight, charcoal text and icons, a gentle shadow.
const LIGHT_STYLE: Style = Style {
    arrow: [([250, 250, 253], 76), ([246, 246, 250], 128), ([236, 236, 242], 168)],
    arrow_rim: Rim { edge: ([0, 0, 0], 14.0, 0.0), highlight: 40.0, shadow: 14.0 },
    capsule: ([250, 250, 253], 132),
    capsule_rim: Rim { edge: ([0, 0, 0], 22.0, 0.0), highlight: 70.0, shadow: 30.0 },
    text: [20, 20, 24],
    icon: [36, 36, 42],
    icon_hot: [10, 10, 14],
    hover_fill: ([0, 0, 0], 20),
    pressed_fill: ([34, 89, 201], 235),
    icon_pressed: [255, 255, 255],
    separator: ([0, 0, 0], 34),
    badge: ([20, 20, 24], [246, 246, 250]),
};

fn style(dark: bool) -> &'static Style {
    if dark { &DARK_STYLE } else { &LIGHT_STYLE }
}

/// The side arrows' diameter at 96 DPI: round buttons as tall as the capsule.
const ARROW_SIZE: i32 = 40;

fn px(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

/// Computes the HUD geometry for `input`.
pub fn layout(input: &HudInput<'_>) -> HudLayout {
    let (vw, vh) = (input.viewport.0 as i32, input.viewport.1 as i32);
    let dpi = input.dpi.max(96);
    let s = |v: i32| px(v, dpi);
    let mut out = HudLayout::default();

    // Side navigation arrows: round buttons centred vertically when the window is big enough
    if input.can_navigate && vw >= s(320) && vh >= s(180) {
        let size = s(ARROW_SIZE);
        let margin = s(14);
        let ay = (vh - size) / 2;
        out.prev_arrow = Some(HudRect { x: margin, y: ay, w: size, h: size });
        out.next_arrow = Some(HudRect { x: vw - margin - size, y: ay, w: size, h: size });
    }

    // Bottom floating capsule
    let pad_x = s(14);
    let gap = s(8);
    let btn_size = s(28);
    let btn_gap = s(4);
    let actions = [
        HudAction::RotateCw,
        HudAction::ToggleFit,
        HudAction::ToggleEditPanel,
        HudAction::ToggleMetadata,
        HudAction::Settings,
    ];
    let buttons_w = actions.len() as i32 * btn_size + (actions.len() as i32 - 1) * btn_gap;
    let badge_w = if input.hdr_active { s(34) } else { 0 };
    let badge_h = s(18);
    let label_w = input.label.map_or(0, |l| l.width as i32);
    let label_h = input.label.map_or(0, |l| l.height as i32);

    let mut inner_w = buttons_w;
    let has_info = label_w > 0 || input.hdr_active;
    if has_info {
        inner_w += gap * 2 + 1; // separator + spacing on both sides
        if label_w > 0 {
            inner_w += label_w;
        }
        if input.hdr_active {
            if label_w > 0 {
                inner_w += gap;
            }
            inner_w += badge_w;
        }
    }

    let cap_w = inner_w + pad_x * 2;
    let cap_h = (label_h + s(18)).max(btn_size + s(12));
    let bottom_margin = s(16);
    if cap_w > vw - s(24) || cap_h > vh - s(48) {
        return out;
    }

    let cx = (vw - cap_w) / 2;
    let cy = vh - bottom_margin - cap_h;
    out.capsule = HudRect { x: cx, y: cy, w: cap_w, h: cap_h };

    let mut cur_x = cx + pad_x;
    if label_w > 0 {
        out.label_pos = (cur_x, cy + (cap_h - label_h) / 2);
        cur_x += label_w;
        if input.hdr_active {
            cur_x += gap;
        }
    }
    if input.hdr_active {
        out.hdr_badge = Some(HudRect { x: cur_x, y: cy + (cap_h - badge_h) / 2, w: badge_w, h: badge_h });
        cur_x += badge_w;
    }
    if has_info {
        cur_x += gap;
        out.sep_x = cur_x;
        cur_x += 1 + gap;
    }

    let btn_y = cy + (cap_h - btn_size) / 2;
    for (i, action) in actions.into_iter().enumerate() {
        let bx = cur_x + i as i32 * (btn_size + btn_gap);
        out.buttons.push((action, HudRect { x: bx, y: btn_y, w: btn_size, h: btn_size }));
    }
    out
}

/// Draws the floating Acrylic HUD onto `frame`.
pub fn draw(frame: &mut Frame, layout: &HudLayout, input: &HudInput<'_>) {
    let dpi = input.dpi.max(96);
    let st = style(input.dark);
    let s = |v: i32| px(v, dpi);
    // a wide, soft blur: the glass shows the image's colours, not its detail
    let blur_r = s(10).clamp(5, 22) as usize;

    // 1. Side navigation arrows
    for (action, rect) in
        [layout.prev_arrow.map(|r| (HudAction::Prev, r)), layout.next_arrow.map(|r| (HudAction::Next, r))]
            .into_iter()
            .flatten()
    {
        let hovered = input.hovered == Some(action);
        let pressed = input.pressed == Some(action);
        let radius = rect.w.min(rect.h) as f32 * 0.5;
        let tint = st.arrow[if pressed { 2 } else { usize::from(hovered) }];
        draw_acrylic_panel(frame, rect, radius, blur_r, tint, st.arrow_rim, dpi);
        let icon_col = if hovered || pressed { st.icon_hot } else { st.icon };
        draw_chevron(frame, rect, action == HudAction::Next, icon_col, dpi);
    }

    if layout.capsule.is_empty() {
        return;
    }

    // 2. Bottom Acrylic floating capsule
    let cap = layout.capsule;
    let radius = cap.h as f32 * 0.5;
    draw_acrylic_panel(frame, cap, radius, blur_r, st.capsule, st.capsule_rim, dpi);

    // 3. Status label
    if let Some(label) = input.label {
        draw_label_at(frame, label, layout.label_pos, st.text);
    }

    // 4. HDR badge
    if let Some(badge) = layout.hdr_badge {
        draw_hdr_badge(frame, badge, st.badge.0, st.badge.1, dpi);
    }

    // 5. Subtle vertical separator
    if layout.sep_x > cap.x {
        let top = cap.y + s(10);
        let bot = cap.y + cap.h - s(10);
        let (col, alpha) = st.separator;
        blend_rect(frame, HudRect { x: layout.sep_x, y: top, w: 1, h: (bot - top).max(1) }, col, alpha);
    }

    // 6. Action icon buttons
    for &(action, rect) in &layout.buttons {
        let hovered = input.hovered == Some(action);
        let pressed = input.pressed == Some(action);
        if pressed {
            draw_rounded_fill(frame, rect, s(7) as f32, st.pressed_fill.0, st.pressed_fill.1);
        } else if hovered {
            draw_rounded_fill(frame, rect, s(7) as f32, st.hover_fill.0, st.hover_fill.1);
        }
        let icon_col = match () {
            _ if pressed => st.icon_pressed,
            _ if hovered => st.icon_hot,
            _ => st.icon,
        };
        match action {
            HudAction::RotateCw => draw_rotate_icon(frame, rect, icon_col, dpi),
            HudAction::ToggleFit => draw_fit_icon(frame, rect, input.is_fitted, icon_col, dpi),
            HudAction::ToggleEditPanel => draw_sliders_icon(frame, rect, icon_col, dpi),
            HudAction::ToggleMetadata => draw_info_icon(frame, rect, icon_col, dpi),
            HudAction::Settings => draw_gear_icon(frame, rect, icon_col, dpi),
            HudAction::Prev | HudAction::Next => {}
        }
    }
}

/// Signed distance to a rounded rectangle centred at `(cx, cy)` with half-extents `(hx, hy)` and
/// corner radius `r`. Negative inside, positive outside.
#[inline]
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let r = r.min(hx).min(hy);
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Signed distance from point `(px, py)` to line segment `(ax, ay) -> (bx, by)`.
#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (pax, pay) = (px - ax, py - ay);
    let (bax, bay) = (bx - ax, by - ay);
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 { ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0) } else { 0.0 };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Draws a frosted Acrylic panel with soft drop shadow, two-pass blurred backdrop, `tint`, and
/// `rim`'s 1 px edge and top highlight (WinUI 3 Acrylic signature).
fn draw_acrylic_panel(
    frame: &mut Frame,
    rect: HudRect,
    radius: f32,
    blur_r: usize,
    (tint, tint_alpha): ([u8; 3], u32),
    rim: Rim,
    dpi: u32,
) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    if fw <= 0 || fh <= 0 || rect.is_empty() {
        return;
    }
    let shadow_pad = px(6, dpi).max(4);
    let bx0 = (rect.x - shadow_pad).clamp(0, fw);
    let by0 = (rect.y - shadow_pad).clamp(0, fh);
    let bx1 = (rect.x + rect.w + shadow_pad).clamp(0, fw);
    let by1 = (rect.y + rect.h + shadow_pad + px(2, dpi)).clamp(0, fh);
    let bw = (bx1 - bx0) as usize;
    let bh = (by1 - by0) as usize;
    if bw == 0 || bh == 0 {
        return;
    }

    // Extract the background region for blurring (plus margin so edges stay smooth)
    let pad = blur_r as i32;
    let sx0 = (rect.x - pad).clamp(0, fw);
    let sy0 = (rect.y - pad).clamp(0, fh);
    let sx1 = (rect.x + rect.w + pad).clamp(0, fw);
    let sy1 = (rect.y + rect.h + pad).clamp(0, fh);
    let sw = (sx1 - sx0) as usize;
    let sh = (sy1 - sy0) as usize;

    let mut blurred = vec![[0u8; 3]; sw * sh];
    {
        let src = frame.pixels();
        for y in 0..sh {
            let fy = (sy0 as usize + y) * fw as usize;
            let row = &mut blurred[y * sw..(y + 1) * sw];
            for x in 0..sw {
                let p = src[fy + sx0 as usize + x];
                row[x] = [(p >> 16) as u8, (p >> 8) as u8, p as u8];
            }
        }
    }
    // Two-pass separable box blur approximates a smooth Gaussian frosted-glass backdrop
    let mut scratch = vec![[0u8; 3]; sw * sh];
    for _ in 0..2 {
        blur_h(&blurred, &mut scratch, sw, sh, blur_r);
        blur_v(&scratch, &mut blurred, sw, sh, blur_r);
    }

    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5;
    let hy = rect.h as f32 * 0.5;
    let shadow_dy = px(2, dpi) as f32;
    let shadow_spread = shadow_pad as f32;
    let inv_tint = 255 - tint_alpha;

    let (pixels, mut hdr) = frame.buffers_mut();
    for y in by0..by1 {
        let row_off = (y * fw) as usize;
        let py = y as f32 + 0.5;
        let top_factor = (1.0 - ((py - rect.y as f32) / rect.h as f32).clamp(0.0, 1.0)).powf(2.0);
        for x in bx0..bx1 {
            let px_f = x as f32 + 0.5;
            let d = sd_rounded_box(px_f, py, cx, cy, hx, hy, radius);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            let idx = row_off + x as usize;
            let orig = pixels[idx];
            let mut r = orig >> 16 & 0xff;
            let mut g = orig >> 8 & 0xff;
            let mut b = orig & 0xff;

            // Soft drop shadow outside the shape (includes the band directly below the
            // bottom edge where `ds <= 0` because the shadow is shifted down by `shadow_dy`)
            if cov < 1.0 {
                let ds = sd_rounded_box(px_f, py - shadow_dy, cx, cy, hx, hy, radius);
                if ds < shadow_spread {
                    let t = (1.0 - (ds.max(0.0) / shadow_spread)).powi(2);
                    let sa = (t * rim.shadow) as u32;
                    let keep = 255 - sa;
                    r = r * keep / 255;
                    g = g * keep / 255;
                    b = b * keep / 255;
                }
            }

            if cov > 0.0 {
                let bx = (x - sx0).clamp(0, sw as i32 - 1) as usize;
                let by = (y - sy0).clamp(0, sh as i32 - 1) as usize;
                let bg = blurred[by * sw + bx];
                // Frosted tint over blurred backdrop
                let mut fr = (u32::from(bg[0]) * inv_tint + u32::from(tint[0]) * tint_alpha) / 255;
                let mut fg = (u32::from(bg[1]) * inv_tint + u32::from(tint[1]) * tint_alpha) / 255;
                let mut fb = (u32::from(bg[2]) * inv_tint + u32::from(tint[2]) * tint_alpha) / 255;

                // Subtle 1 px border, stronger towards the top (WinUI 3 Acrylic edge)
                let (edge, edge_base, edge_top) = rim.edge;
                let mix = |c: u32, to: u8, a: u32| (c * (255 - a) + u32::from(to) * a) / 255;
                if d > -1.45 {
                    let border_cov = (1.0 - (d + 0.5).abs()).clamp(0.0, 1.0);
                    let ba = (((edge_base + edge_top * top_factor) * border_cov) as u32).min(255);
                    fr = mix(fr, edge[0], ba);
                    fg = mix(fg, edge[1], ba);
                    fb = mix(fb, edge[2], ba);
                }
                // A white specular rim just inside the top edge
                if rim.highlight > 0.0 && d > -2.6 && d < -0.4 {
                    let rim_cov = (1.0 - (d + 1.5).abs()).clamp(0.0, 1.0);
                    let ha = ((rim.highlight * top_factor * rim_cov) as u32).min(255);
                    fr = mix(fr, 255, ha);
                    fg = mix(fg, 255, ha);
                    fb = mix(fb, 255, ha);
                }

                let ca = (cov * 255.0).round() as u32;
                let inv_ca = 255 - ca;
                r = (r * inv_ca + fr * ca) / 255;
                g = (g * inv_ca + fg * ca) / 255;
                b = (b * inv_ca + fb * ca) / 255;
                if let Some(h) = hdr.as_deref_mut() {
                    h[idx] = [0; 4];
                }
            }
            pixels[idx] = (r << 16) | (g << 8) | b;
        }
    }
}

fn blur_h(src: &[[u8; 3]], dst: &mut [[u8; 3]], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    for y in 0..h {
        let srow = &src[y * w..(y + 1) * w];
        let drow = &mut dst[y * w..(y + 1) * w];
        let mut sr = u32::from(srow[0][0]) * (radius as u32 + 1);
        let mut sg = u32::from(srow[0][1]) * (radius as u32 + 1);
        let mut sb = u32::from(srow[0][2]) * (radius as u32 + 1);
        for k in 1..=radius {
            let p = srow[k.min(w - 1)];
            sr += u32::from(p[0]);
            sg += u32::from(p[1]);
            sb += u32::from(p[2]);
        }
        for x in 0..w {
            drow[x] = [(sr / win) as u8, (sg / win) as u8, (sb / win) as u8];
            let sub = srow[x.saturating_sub(radius)];
            let add = srow[(x + radius + 1).min(w - 1)];
            sr = sr + u32::from(add[0]) - u32::from(sub[0]);
            sg = sg + u32::from(add[1]) - u32::from(sub[1]);
            sb = sb + u32::from(add[2]) - u32::from(sub[2]);
        }
    }
}

fn blur_v(src: &[[u8; 3]], dst: &mut [[u8; 3]], w: usize, h: usize, radius: usize) {
    let win = (radius * 2 + 1) as u32;
    for x in 0..w {
        let first = src[x];
        let mut sr = u32::from(first[0]) * (radius as u32 + 1);
        let mut sg = u32::from(first[1]) * (radius as u32 + 1);
        let mut sb = u32::from(first[2]) * (radius as u32 + 1);
        for k in 1..=radius {
            let p = src[k.min(h - 1) * w + x];
            sr += u32::from(p[0]);
            sg += u32::from(p[1]);
            sb += u32::from(p[2]);
        }
        for y in 0..h {
            dst[y * w + x] = [(sr / win) as u8, (sg / win) as u8, (sb / win) as u8];
            let sub = src[y.saturating_sub(radius) * w + x];
            let add = src[(y + radius + 1).min(h - 1) * w + x];
            sr = sr + u32::from(add[0]) - u32::from(sub[0]);
            sg = sg + u32::from(add[1]) - u32::from(sub[1]);
            sb = sb + u32::from(add[2]) - u32::from(sub[2]);
        }
    }
}

#[inline]
fn blend_pixel(pixels: &mut [u32], hdr: &mut Option<&mut [[u16; 4]]>, idx: usize, col: [u8; 3], alpha: u32) {
    if alpha == 0 {
        return;
    }
    let p = pixels[idx];
    let inv = 255 - alpha;
    let r = ((p >> 16 & 0xff) * inv + u32::from(col[0]) * alpha) / 255;
    let g = ((p >> 8 & 0xff) * inv + u32::from(col[1]) * alpha) / 255;
    let b = ((p & 0xff) * inv + u32::from(col[2]) * alpha) / 255;
    pixels[idx] = (r << 16) | (g << 8) | b;
    if let Some(h) = hdr.as_deref_mut() {
        h[idx] = [0; 4];
    }
}

fn blend_rect(frame: &mut Frame, rect: HudRect, col: [u8; 3], alpha: u32) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let x0 = rect.x.clamp(0, fw);
    let y0 = rect.y.clamp(0, fh);
    let x1 = (rect.x + rect.w).clamp(0, fw);
    let y1 = (rect.y + rect.h).clamp(0, fh);
    let (pixels, mut hdr) = frame.buffers_mut();
    for y in y0..y1 {
        let row = (y * fw) as usize;
        for x in x0..x1 {
            blend_pixel(pixels, &mut hdr, row + x as usize, col, alpha);
        }
    }
}

fn draw_rounded_fill(frame: &mut Frame, rect: HudRect, radius: f32, col: [u8; 3], alpha: u32) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let x0 = rect.x.clamp(0, fw);
    let y0 = rect.y.clamp(0, fh);
    let x1 = (rect.x + rect.w).clamp(0, fw);
    let y1 = (rect.y + rect.h).clamp(0, fh);
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let hx = rect.w as f32 * 0.5;
    let hy = rect.h as f32 * 0.5;
    let (pixels, mut hdr) = frame.buffers_mut();
    for y in y0..y1 {
        let row = (y * fw) as usize;
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let d = sd_rounded_box(x as f32 + 0.5, py, cx, cy, hx, hy, radius);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let a = ((cov * alpha as f32).round() as u32).min(255);
                blend_pixel(pixels, &mut hdr, row + x as usize, col, a);
            }
        }
    }
}

/// Linear-light lookup tables for blending text: sRGB to linear (12 bits), linear back to sRGB,
/// and coverage curves for dark and for light ink.
struct GammaLuts {
    to_linear: [u16; 256],
    to_srgb: Vec<u8>,
    /// Dark ink on lighter glass: linear blending alone thins anti-aliased edges, so partial
    /// coverage is lifted a little (keeps thin stems from washing out).
    cov_dark_ink: [u8; 256],
    /// Light ink on darker glass: linear blending alone fattens edges, so partial coverage is
    /// eased a little.
    cov_light_ink: [u8; 256],
}

const LINEAR_MAX: u32 = 4095;

fn gamma_luts() -> &'static GammaLuts {
    static LUTS: OnceLock<GammaLuts> = OnceLock::new();
    LUTS.get_or_init(|| {
        let decode = |s: f64| if s <= 0.040_45 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) };
        let encode = |l: f64| if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        let to_linear = std::array::from_fn(|i| (decode(i as f64 / 255.0) * f64::from(LINEAR_MAX)).round() as u16);
        let to_srgb =
            (0..=LINEAR_MAX).map(|l| (encode(f64::from(l) / f64::from(LINEAR_MAX)) * 255.0).round() as u8).collect();
        let curve = |exp: f64| -> [u8; 256] {
            std::array::from_fn(|i| ((i as f64 / 255.0).powf(exp) * 255.0).round().clamp(0.0, 255.0) as u8)
        };
        GammaLuts { to_linear, to_srgb, cov_dark_ink: curve(0.72), cov_light_ink: curve(1.1) }
    })
}

/// Blends `label`'s coverage at `pos` in `col`, in linear light (as light mixes) through
/// [`gamma_luts`], so edges keep a steady weight in both looks.
fn draw_label_at(frame: &mut Frame, label: &Label, pos: (i32, i32), col: [u8; 3]) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let (lw, lh) = (label.width as i32, label.height as i32);
    let luts = gamma_luts();
    let ink = col.map(|c| u32::from(luts.to_linear[c as usize]));
    let dark_ink = u32::from(col[0]) * 2126 + u32::from(col[1]) * 7152 + u32::from(col[2]) * 722 < 128 * 10000;
    let curve = if dark_ink { &luts.cov_dark_ink } else { &luts.cov_light_ink };
    let (pixels, mut hdr) = frame.buffers_mut();
    for gy in 0..lh {
        let y = pos.1 + gy;
        if !(0..fh).contains(&y) {
            continue;
        }
        let frow = (y * fw) as usize;
        let lrow = (gy * lw) as usize;
        for gx in 0..lw {
            let x = pos.0 + gx;
            if !(0..fw).contains(&x) {
                continue;
            }
            let cov = label.coverage[lrow + gx as usize];
            if cov == 0 {
                continue;
            }
            let idx = frow + x as usize;
            pixels[idx] = if cov == 255 {
                (u32::from(col[0]) << 16) | (u32::from(col[1]) << 8) | u32::from(col[2])
            } else {
                let a = u32::from(curve[cov as usize]);
                let p = pixels[idx];
                let mix = |shift: u32, ink: u32| {
                    let back = u32::from(luts.to_linear[(p >> shift & 0xff) as usize]);
                    u32::from(luts.to_srgb[((back * (255 - a) + ink * a + 127) / 255) as usize]) << shift
                };
                mix(16, ink[0]) | mix(8, ink[1]) | mix(0, ink[2])
            };
            if let Some(h) = hdr.as_deref_mut() {
                h[idx] = [0; 4];
            }
        }
    }
}

/// Draws a rounded "HDR" pill in `colour` with crisp vector strokes in `ink`.
fn draw_hdr_badge(frame: &mut Frame, rect: HudRect, colour: [u8; 3], ink: [u8; 3], dpi: u32) {
    let radius = px(5, dpi) as f32;
    draw_rounded_fill(frame, rect, radius, colour, 235);
    // Crisp vector strokes for "H D R" inside the badge
    let stroke = (px(1, dpi) as f32 * 0.72).max(0.65);
    let x0 = rect.x as f32 + rect.w as f32 * 0.17;
    let y0 = rect.y as f32 + rect.h as f32 * 0.27;
    let gh = rect.h as f32 * 0.46;
    let gw = rect.w as f32 * 0.17;
    let step = rect.w as f32 * 0.245;

    // H
    draw_segment(frame, (x0, y0), (x0, y0 + gh), stroke, ink);
    draw_segment(frame, (x0 + gw, y0), (x0 + gw, y0 + gh), stroke, ink);
    draw_segment(frame, (x0, y0 + gh * 0.5), (x0 + gw, y0 + gh * 0.5), stroke, ink);

    // D
    let dx = x0 + step;
    draw_segment(frame, (dx, y0), (dx, y0 + gh), stroke, ink);
    draw_segment(frame, (dx, y0), (dx + gw * 0.65, y0), stroke, ink);
    draw_segment(frame, (dx + gw * 0.65, y0), (dx + gw, y0 + gh * 0.28), stroke, ink);
    draw_segment(frame, (dx + gw, y0 + gh * 0.28), (dx + gw, y0 + gh * 0.72), stroke, ink);
    draw_segment(frame, (dx + gw, y0 + gh * 0.72), (dx + gw * 0.65, y0 + gh), stroke, ink);
    draw_segment(frame, (dx + gw * 0.65, y0 + gh), (dx, y0 + gh), stroke, ink);

    // R
    let rx = x0 + step * 2.0;
    draw_segment(frame, (rx, y0), (rx, y0 + gh), stroke, ink);
    draw_segment(frame, (rx, y0), (rx + gw * 0.75, y0), stroke, ink);
    draw_segment(frame, (rx + gw * 0.75, y0), (rx + gw, y0 + gh * 0.22), stroke, ink);
    draw_segment(frame, (rx + gw, y0 + gh * 0.22), (rx + gw * 0.75, y0 + gh * 0.5), stroke, ink);
    draw_segment(frame, (rx + gw * 0.75, y0 + gh * 0.5), (rx, y0 + gh * 0.5), stroke, ink);
    draw_segment(frame, (rx + gw * 0.55, y0 + gh * 0.5), (rx + gw, y0 + gh), stroke, ink);
}

fn draw_segment(frame: &mut Frame, a: (f32, f32), b: (f32, f32), half_w: f32, col: [u8; 3]) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let pad = half_w.ceil() as i32 + 2;
    let x0 = (a.0.min(b.0).floor() as i32 - pad).clamp(0, fw);
    let y0 = (a.1.min(b.1).floor() as i32 - pad).clamp(0, fh);
    let x1 = (a.0.max(b.0).ceil() as i32 + pad).clamp(0, fw);
    let y1 = (a.1.max(b.1).ceil() as i32 + pad).clamp(0, fh);
    let (pixels, mut hdr) = frame.buffers_mut();
    for y in y0..y1 {
        let row = (y * fw) as usize;
        let py = y as f32 + 0.5;
        for x in x0..x1 {
            let d = sd_segment(x as f32 + 0.5, py, a.0, a.1, b.0, b.1) - half_w;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(pixels, &mut hdr, row + x as usize, col, (cov * 255.0).round() as u32);
            }
        }
    }
}

fn draw_disc(frame: &mut Frame, c: (f32, f32), radius: f32, col: [u8; 3]) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let pad = radius.ceil() as i32 + 2;
    let x0 = (c.0.floor() as i32 - pad).clamp(0, fw);
    let y0 = (c.1.floor() as i32 - pad).clamp(0, fh);
    let x1 = (c.0.ceil() as i32 + pad).clamp(0, fw);
    let y1 = (c.1.ceil() as i32 + pad).clamp(0, fh);
    let (pixels, mut hdr) = frame.buffers_mut();
    for y in y0..y1 {
        let row = (y * fw) as usize;
        let dy = y as f32 + 0.5 - c.1;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - c.0;
            let d = (dx * dx + dy * dy).sqrt() - radius;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(pixels, &mut hdr, row + x as usize, col, (cov * 255.0).round() as u32);
            }
        }
    }
}

fn draw_ring(frame: &mut Frame, c: (f32, f32), radius: f32, half_w: f32, col: [u8; 3], gap_angle: Option<(f32, f32)>) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let pad = (radius + half_w).ceil() as i32 + 2;
    let x0 = (c.0.floor() as i32 - pad).clamp(0, fw);
    let y0 = (c.1.floor() as i32 - pad).clamp(0, fh);
    let x1 = (c.0.ceil() as i32 + pad).clamp(0, fw);
    let y1 = (c.1.ceil() as i32 + pad).clamp(0, fh);
    let (pixels, mut hdr) = frame.buffers_mut();
    for y in y0..y1 {
        let row = (y * fw) as usize;
        let dy = y as f32 + 0.5 - c.1;
        for x in x0..x1 {
            let dx = x as f32 + 0.5 - c.0;
            if let Some((a0, a1)) = gap_angle {
                let ang = dy.atan2(dx);
                if ang > a0 && ang < a1 {
                    continue;
                }
            }
            let d = ((dx * dx + dy * dy).sqrt() - radius).abs() - half_w;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(pixels, &mut hdr, row + x as usize, col, (cov * 255.0).round() as u32);
            }
        }
    }
}

fn draw_chevron(frame: &mut Frame, rect: HudRect, right: bool, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let dx = px(4, dpi) as f32;
    let dy = px(6, dpi) as f32;
    // a refined 1.5 px stroke at 96 DPI
    let hw = (dpi as f32 / 96.0 * 0.75).max(0.75);
    let (x_back, x_tip) = if right { (cx - dx * 0.6, cx + dx * 0.8) } else { (cx + dx * 0.6, cx - dx * 0.8) };
    draw_segment(frame, (x_back, cy - dy), (x_tip, cy), hw, col);
    draw_segment(frame, (x_tip, cy), (x_back, cy + dy), hw, col);
}

fn draw_rotate_icon(frame: &mut Frame, rect: HudRect, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let r = px(6, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.8).max(0.75);
    // Open circle with gap in upper-right quadrant, plus clockwise arrowhead
    draw_ring(frame, (cx, cy), r, hw, col, Some((-0.95, 0.15)));
    let tip = (cx + r * 0.72, cy - r * 0.68);
    let a = px(3, dpi) as f32;
    draw_segment(frame, (tip.0 - a, tip.1 - a * 0.2), tip, hw, col);
    draw_segment(frame, (tip.0 + a * 0.15, tip.1 - a), tip, hw, col);
}

fn draw_fit_icon(frame: &mut Frame, rect: HudRect, is_fitted: bool, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let r = px(6, dpi) as f32;
    let leg = px(4, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.8).max(0.75);
    if is_fitted {
        // Expand outward (switch to 100%)
        for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let corner = (cx + sx * r, cy + sy * r);
            draw_segment(frame, corner, (corner.0 - sx * leg, corner.1), hw, col);
            draw_segment(frame, corner, (corner.0, corner.1 - sy * leg), hw, col);
        }
        draw_disc(frame, (cx, cy), hw * 1.4, col);
    } else {
        // Fit back to window (inward frame)
        for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
            let corner = (cx + sx * r, cy + sy * r);
            draw_segment(frame, corner, (corner.0 - sx * leg, corner.1), hw, col);
            draw_segment(frame, corner, (corner.0, corner.1 - sy * leg), hw, col);
        }
    }
}

fn draw_sliders_icon(frame: &mut Frame, rect: HudRect, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let half = px(6, dpi) as f32;
    let dy = px(4, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.75).max(0.7);
    let knob = (px(2, dpi) as f32 * 0.95).max(1.8);
    for (row_y, kx) in [(cy - dy, cx - half * 0.35), (cy, cx + half * 0.4), (cy + dy, cx - half * 0.1)] {
        draw_segment(frame, (cx - half, row_y), (cx + half, row_y), hw, col);
        draw_disc(frame, (kx, row_y), knob, col);
    }
}

/// An "i" in a circle: the ring at the gear's outer radius and stroke, a dot and a stem.
fn draw_info_icon(frame: &mut Frame, rect: HudRect, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let r = px(7, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.8).max(0.75);
    draw_ring(frame, (cx, cy), r, hw, col, None);
    let u = r / 7.0;
    draw_disc(frame, (cx, cy - u * 3.4), hw * 1.35, col);
    draw_segment(frame, (cx, cy - u * 0.9), (cx, cy + u * 3.6), hw, col);
}

fn draw_gear_icon(frame: &mut Frame, rect: HudRect, col: [u8; 3], dpi: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let r_inner = px(3, dpi) as f32;
    let r_outer = px(6, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.8).max(0.75);
    draw_ring(frame, (cx, cy), r_inner, hw, col, None);
    for i in 0..6 {
        let ang = i as f32 * std::f32::consts::TAU / 6.0;
        let (ca, sa) = (ang.cos(), ang.sin());
        draw_segment(
            frame,
            (cx + ca * (r_inner + hw), cy + sa * (r_inner + hw)),
            (cx + ca * r_outer, cy + sa * r_outer),
            hw,
            col,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::HdrTarget;

    #[test]
    fn layout_places_capsule_and_arrows_and_hit_tests() {
        let label = Label { width: 120, height: 16, coverage: vec![255; 120 * 16] };
        let input = HudInput {
            viewport: (800, 600),
            dpi: 96,
            label: Some(&label),
            hdr_active: true,
            can_navigate: true,
            is_fitted: true,
            hovered: None,
            pressed: None,
            dark: true,
        };
        let lay = layout(&input);
        assert!(!lay.capsule.is_empty());
        assert!(lay.hdr_badge.is_some());
        assert!(lay.prev_arrow.is_some() && lay.next_arrow.is_some());
        assert_eq!(lay.buttons.len(), 5);
        // the info button sits between the edit panel's and the settings'
        let order: Vec<HudAction> = lay.buttons.iter().map(|(a, _)| *a).collect();
        assert_eq!(
            order,
            [
                HudAction::RotateCw,
                HudAction::ToggleFit,
                HudAction::ToggleEditPanel,
                HudAction::ToggleMetadata,
                HudAction::Settings
            ]
        );

        // the arrows are discs: hit in the middle and near the rim, not in the corners of the box
        let prev = lay.prev_arrow.unwrap();
        let mid = |r: HudRect| (f64::from(r.x) + f64::from(r.w) / 2.0, f64::from(r.y) + f64::from(r.h) / 2.0);
        assert_eq!(lay.hit_test(mid(prev).0, mid(prev).1), Some(HudAction::Prev));
        assert_eq!(lay.hit_test(f64::from(prev.x + 2), mid(prev).1), Some(HudAction::Prev));
        assert_eq!(lay.hit_test(f64::from(prev.x + 2), f64::from(prev.y + 2)), None);
        assert!(!lay.hits_any(f64::from(prev.x + 2), f64::from(prev.y + 2)));
        let next = lay.next_arrow.unwrap();
        assert_eq!(lay.hit_test(mid(next).0, mid(next).1), Some(HudAction::Next));
        assert_eq!(lay.hit_test(mid(next).0, f64::from(next.y + next.h - 2)), Some(HudAction::Next));
        assert_eq!(lay.hit_test(f64::from(next.x + next.w - 2), f64::from(next.y + next.h - 2)), None);
        for &(action, r) in &lay.buttons {
            assert_eq!(lay.hit_test(f64::from(r.x + r.w / 2), f64::from(r.y + r.h / 2)), Some(action));
        }
        assert_eq!(lay.hit_test(10.0, 10.0), None);
        assert!(!lay.hits_any(10.0, 10.0));
        assert!(lay.hits_any(f64::from(lay.capsule.x + 4), f64::from(lay.capsule.y + 4)));
    }

    #[test]
    fn draw_blends_acrylic_surface_and_clears_hdr_layer() {
        let mut frame = Frame::new(480, 240);
        frame.set_hdr(Some(HdrTarget { headroom: 4.0, sdr_white: 2.5 }));
        // Fill frame with a bright colour and non-zero HDR sentinel
        {
            let (pxs, hdr) = frame.buffers_mut();
            pxs.fill(0x00ff_8844);
            if let Some(h) = hdr {
                h.fill([0x3c00; 4]);
            }
        }
        let label = Label { width: 40, height: 12, coverage: vec![200; 40 * 12] };
        let input = HudInput {
            viewport: (480, 240),
            dpi: 96,
            label: Some(&label),
            hdr_active: true,
            can_navigate: true,
            is_fitted: false,
            hovered: Some(HudAction::RotateCw),
            pressed: None,
            dark: true,
        };
        let lay = layout(&input);
        draw(&mut frame, &lay, &input);

        // Outside the HUD: untouched bright colour
        assert_eq!(frame.rgb(4, 4), [255, 136, 68]);
        // Inside the Acrylic capsule (its glass, between label and separator): darkened & tinted
        // yet translucent (the orange still shows through), and HDR layer cleared
        let cx = (lay.sep_x - 3) as u32;
        let cy = (lay.capsule.y + lay.capsule.h / 2) as u32;
        let mid = frame.rgb(cx, cy);
        assert!(mid[0] < 200 && mid[0] > 100, "expected translucent frosted pixel, got {mid:?}");
        assert!(mid[0] > mid[2] + 20, "the backdrop's hue shows through, got {mid:?}");
        let mut scrgb = vec![[0u16; 4]; 480];
        frame.scrgb_into(cy as usize..cy as usize + 1, &mut scrgb);
        // If HDR had NOT been cleared, alpha would still be 0x3c00 with raw 0x3c00 RGB (1.0),
        // whereas SDR-blended pixels carry srgb_decode(mid) * 2.5 != 1.0
        assert_ne!(scrgb[cx as usize], [0x3c00; 4], "HUD must override HDR layer");
    }

    /// The capsule over a uniform backdrop `back`, drawn in the dark or light look: the frame,
    /// the layout and where the label is.
    fn drawn_over(back: u32, dark: bool) -> (Frame, HudLayout) {
        drawn_with(back, dark, None)
    }

    /// The same with one of the capsule's buttons held down.
    fn drawn_with(back: u32, dark: bool, pressed: Option<HudAction>) -> (Frame, HudLayout) {
        let mut frame = Frame::new(480, 240);
        frame.set_hdr(Some(HdrTarget { headroom: 4.0, sdr_white: 2.5 }));
        {
            let (pxs, hdr) = frame.buffers_mut();
            pxs.fill(back);
            if let Some(h) = hdr {
                h.fill([0x3c00; 4]);
            }
        }
        let label = Label { width: 40, height: 12, coverage: vec![255; 40 * 12] };
        let input = HudInput {
            viewport: (480, 240),
            dpi: 96,
            label: Some(&label),
            hdr_active: true,
            can_navigate: true,
            is_fitted: false,
            hovered: None,
            pressed,
            dark,
        };
        let lay = layout(&input);
        draw(&mut frame, &lay, &input);
        (frame, lay)
    }

    /// The "HDR" pill is neutral in both looks, light with dark letters on the dark glass and
    /// the other way round on the light one: it is not the accent, which marks a pressed button.
    #[test]
    fn the_hdr_badge_is_neutral_with_inverted_letters() {
        for (dark, back) in [(true, 0x001a_1a1c), (true, 0x00f0_f0f0), (false, 0x001a_1a1c), (false, 0x00f0_f0f0)] {
            let at = format!("dark {dark} over {back:06x}");
            let (frame, lay) = drawn_over(back, dark);
            let r = lay.hdr_badge.unwrap();
            // above the letters, clear of the rounded corners
            let fill = frame.rgb((r.x + r.w / 2) as u32, (r.y + 2) as u32);
            let (low, high) = (*fill.iter().min().unwrap(), *fill.iter().max().unwrap());
            assert!(high - low <= 8, "{at}: a neutral pill, not a coloured one: {fill:?}");
            if dark {
                assert!(luma(fill) > 215, "{at}: a light pill: {fill:?}");
            } else {
                assert!(luma(fill) < 50, "{at}: a dark pill: {fill:?}");
            }
            // the letters are the far end from the pill
            let inside = (r.y..r.y + r.h).flat_map(|y| (r.x..r.x + r.w).map(move |x| (x as u32, y as u32)));
            let lumas: Vec<u32> = inside.map(|(x, y)| luma(frame.rgb(x, y))).collect();
            let letters = if dark { *lumas.iter().min().unwrap() } else { *lumas.iter().max().unwrap() };
            assert!(letters.abs_diff(luma(fill)) > 120, "{at}: letters {letters} on {fill:?}");
        }
    }

    /// A button held down is filled with the accent of its look (orange on the dark glass, blue
    /// on the light one) whatever is behind the glass, and its icon is drawn in the colour that
    /// reads on the accent.
    #[test]
    fn a_pressed_button_is_the_accent_with_its_own_ink() {
        for (dark, back) in [(true, 0x001a_1a1c), (true, 0x00f0_f0f0), (false, 0x001a_1a1c), (false, 0x00f0_f0f0)] {
            let at = format!("dark {dark} over {back:06x}");
            let (frame, lay) = drawn_with(back, dark, Some(HudAction::ToggleMetadata));
            let (_, r) = *lay.buttons.iter().find(|(a, _)| *a == HudAction::ToggleMetadata).unwrap();
            let (cx, cy) = ((r.x + r.w / 2) as u32, (r.y + r.h / 2) as u32);
            // above the icon, clear of the rounded corners
            let [red, green, blue] = frame.rgb(cx, r.y as u32 + 2).map(i32::from);
            if dark {
                assert!(red > green && green > blue && red - blue > 100, "{at}: orange: {red}, {green}, {blue}");
            } else {
                assert!(blue > green && green > red && blue - red > 100, "{at}: blue: {red}, {green}, {blue}");
            }
            // the stem of the "i": black on the orange, white on the blue
            let fill = luma(frame.rgb(cx, r.y as u32 + 2));
            let stem = luma(frame.rgb(cx, cy + 2));
            assert!(if dark { stem + 60 < fill } else { stem > fill + 60 }, "{at}: stem {stem} on {fill}");
            // the buttons beside it are left as they were
            let (_, other) = *lay.buttons.iter().find(|(a, _)| *a == HudAction::Settings).unwrap();
            let (plain, _) = drawn_over(back, dark);
            let corner = ((other.x + 2) as u32, (other.y + 2) as u32);
            assert_eq!(frame.rgb(corner.0, corner.1), plain.rgb(corner.0, corner.1), "{at}");
        }
    }

    /// The glass takes its accent from the windows' palette: one accent per look, everywhere.
    #[cfg(windows)]
    #[test]
    fn the_pressed_fill_is_the_palette_accent() {
        use crate::win::theme::{DARK, LIGHT};
        let bytes = |c: u32| [c as u8, (c >> 8) as u8, (c >> 16) as u8];
        for (style, palette) in [(&DARK_STYLE, DARK), (&LIGHT_STYLE, LIGHT)] {
            assert_eq!(style.pressed_fill.0, bytes(palette.accent));
            assert_eq!(style.icon_pressed, bytes(palette.on_accent));
        }
    }

    /// The info button's "i": a ring, a dot above the centre and a stem below it, in the icon
    /// colour of each look, with the same stroke as the gear beside it.
    #[test]
    fn the_info_button_draws_a_circled_i_in_both_looks() {
        for (dark, back) in [(true, 0x0080_8080), (false, 0x0040_4040)] {
            let (frame, lay) = drawn_over(back, dark);
            let (_, r) = *lay.buttons.iter().find(|(a, _)| *a == HudAction::ToggleMetadata).unwrap();
            let (cx, cy) = ((r.x + r.w / 2) as u32, (r.y + r.h / 2) as u32);
            let glass = frame.rgb(r.x as u32 + 2, r.y as u32 + 2);
            let ink = |x: u32, y: u32| luma(frame.rgb(x, y)).abs_diff(luma(glass)) > 40;
            assert!(ink(cx, cy - 3), "dot (dark {dark})");
            assert!(ink(cx, cy + 2), "stem (dark {dark})");
            assert!(!ink(cx, cy - 6), "gap between the dot and the ring top (dark {dark})");
            assert!(ink(cx + 7, cy) && ink(cx - 7, cy) && ink(cx, cy - 7) && ink(cx, cy + 7), "ring (dark {dark})");
            assert!(!ink(cx + 4, cy), "the ring is hollow (dark {dark})");
            // light ink on the dark glass, dark ink on the light glass
            let stem = luma(frame.rgb(cx, cy + 2));
            assert_eq!(stem > luma(glass), dark, "ink contrast (dark {dark})");
        }
    }

    fn luma(p: [u8; 3]) -> u32 {
        (u32::from(p[0]) * 2126 + u32::from(p[1]) * 7152 + u32::from(p[2]) * 722) / 10000
    }

    /// Both looks are translucent glass: the backdrop shows through (the same glass is clearly
    /// lighter over a bright canvas than over a dark one), yet the glass leans towards its tint
    /// and the text stands well clear of it. Both clear the HDR layer under them and leave the
    /// rest of the frame alone.
    #[test]
    fn light_and_dark_acrylic_are_translucent_and_keep_text_readable() {
        let dark_canvas = 0x001a_1a1c;
        let bright_canvas = 0x00f0_f0f0;
        let glass_of = |frame: &Frame, lay: &HudLayout| {
            // the glass between the label and the separator, away from the edge
            frame.rgb((lay.sep_x - 3) as u32, (lay.capsule.y + lay.capsule.h / 2) as u32)
        };
        for dark in [false, true] {
            let (over_dark, lay) = drawn_over(dark_canvas, dark);
            let (over_bright, _) = drawn_over(bright_canvas, dark);
            let (a, b) = (luma(glass_of(&over_dark, &lay)), luma(glass_of(&over_bright, &lay)));
            assert!(b > a + 80, "dark {dark}: the image shows through the glass ({a} over dark, {b} over bright)");
            if dark {
                assert!(a < 40 && b < 160, "smoky glass: {a}, {b}");
            } else {
                assert!(a > 110 && b > 230, "frosted white glass: {a}, {b}");
            }
        }
        for (back, dark) in [(dark_canvas, false), (bright_canvas, false), (dark_canvas, true), (bright_canvas, true)] {
            let (frame, lay) = drawn_over(back, dark);
            let at = format!("dark {dark} over {back:06x}");
            assert_eq!(frame.rgb(4, 4), [(back >> 16) as u8, (back >> 8) as u8, back as u8], "{at}: outside");
            let glass = glass_of(&frame, &lay);
            // a pixel of the (fully covered) label: exactly the ink
            let text = frame.rgb((lay.label_pos.0 + 20) as u32, (lay.label_pos.1 + 6) as u32);
            assert_eq!(text, if dark { [246, 246, 250] } else { [20, 20, 24] }, "{at}");
            assert!(luma(text).abs_diff(luma(glass)) > 90, "{at}: text {text:?} on glass {glass:?}");
            let y = (lay.capsule.y + lay.capsule.h / 2) as usize;
            let mut scrgb = vec![[0u16; 4]; 480];
            frame.scrgb_into(y..y + 1, &mut scrgb);
            assert_ne!(scrgb[(lay.sep_x - 3) as usize], [0x3c00; 4], "{at}: HUD must override HDR layer");
        }
        // the light capsule's rim is darker than its glass (a hairline frames it on white)
        let (frame, lay) = drawn_over(bright_canvas, false);
        let cy = (lay.capsule.y + lay.capsule.h / 2) as u32;
        let rim = frame.rgb(lay.capsule.x as u32, cy);
        let glass = frame.rgb((lay.sep_x - 3) as u32, cy);
        assert!(luma(rim) < luma(glass), "rim {rim:?} vs glass {glass:?}");
    }

    /// The side arrows are round (40 × 40 at 96 DPI, scaled with the DPI, the glass drawn as a
    /// disc) and inset from the edges, and so faint at rest that most of the image shows through;
    /// hovering and pressing make them more solid.
    #[test]
    fn side_arrows_are_round_faint_and_brighten_when_pointed_at() {
        for dpi in [96, 144, 192] {
            let input = HudInput {
                viewport: (1200, 800),
                dpi,
                label: None,
                hdr_active: false,
                can_navigate: true,
                is_fitted: true,
                hovered: None,
                pressed: None,
                dark: true,
            };
            let lay = layout(&input);
            let (prev, next) = (lay.prev_arrow.unwrap(), lay.next_arrow.unwrap());
            assert_eq!((prev.w, prev.h), (px(40, dpi), px(40, dpi)), "at {dpi} DPI");
            assert_eq!((next.w, next.h), (prev.w, prev.h));
            assert!(prev.x >= px(12, dpi) && 1200 - (next.x + next.w) == prev.x, "inset evenly at {dpi} DPI");
            assert_eq!(prev.y + prev.h / 2, 400, "centred");
        }
        for style in [&DARK_STYLE, &LIGHT_STYLE] {
            let [rest, hover, pressed] = style.arrow.map(|(_, a)| a);
            assert!(rest <= 80 && rest < hover && hover < pressed, "{rest} {hover} {pressed}");
            assert!(style.capsule.1 < 140, "translucent capsule: {}", style.capsule.1);
            assert!(style.arrow_rim.shadow < style.capsule_rim.shadow);
        }
        // at rest over a bright canvas, the arrow's middle stays close to the canvas
        let back = 0x00f0_f0f0;
        let mut frame = Frame::new(480, 240);
        frame.buffers_mut().0.fill(back);
        let mut input = HudInput {
            viewport: (480, 240),
            dpi: 96,
            label: None,
            hdr_active: false,
            can_navigate: true,
            is_fitted: true,
            hovered: None,
            pressed: None,
            dark: true,
        };
        let lay = layout(&input);
        let prev = lay.prev_arrow.unwrap();
        // a glass pixel beside the chevron
        let at = ((prev.x + 6) as u32, (prev.y + prev.h / 2) as u32);
        draw(&mut frame, &lay, &input);
        let rest = luma(frame.rgb(at.0, at.1));
        frame.buffers_mut().0.fill(back);
        input.hovered = Some(HudAction::Prev);
        draw(&mut frame, &lay, &input);
        let hovered = luma(frame.rgb(at.0, at.1));
        assert!(rest > 170, "faint at rest: {rest}");
        assert!(hovered + 40 < rest, "more solid when hovered: {hovered} vs {rest}");

        // a disc: the glass reaches the rim on both axes and leaves the corners of its box alone
        let canvas = luma([0xf0; 3]);
        let (cx, cy) = ((prev.x + prev.w / 2) as u32, (prev.y + prev.h / 2) as u32);
        let glass = |x: u32, y: u32| luma(frame.rgb(x, y)) + 40 < canvas;
        assert!(glass(prev.x as u32 + 3, cy) && glass((prev.x + prev.w) as u32 - 4, cy), "left and right of the disc");
        assert!(glass(cx, prev.y as u32 + 3) && glass(cx, (prev.y + prev.h) as u32 - 4), "top and bottom of the disc");
        for (x, y) in [(0, 0), (prev.w - 1, 0), (0, prev.h - 1), (prev.w - 1, prev.h - 1)] {
            let at = ((prev.x + x) as u32, (prev.y + y) as u32);
            assert!(luma(frame.rgb(at.0, at.1)).abs_diff(canvas) <= 12, "corner {x}, {y} is not glass");
        }
    }

    /// Text is blended in linear light: full coverage is exactly the ink, none leaves the glass,
    /// and half-covered light ink on dark glass comes out brighter than a plain sRGB mix (the
    /// stems keep their weight instead of looking thin and grey).
    #[test]
    fn label_edges_blend_in_linear_light() {
        let label = Label { width: 3, height: 1, coverage: vec![0, 128, 255] };
        let mut frame = Frame::new(3, 1);
        frame.buffers_mut().0.fill(0x0014_1418);
        draw_label_at(&mut frame, &label, (0, 0), [246, 246, 250]);
        assert_eq!(frame.rgb(0, 0), [20, 20, 24]);
        assert_eq!(frame.rgb(2, 0), [246, 246, 250]);
        let mid = frame.rgb(1, 0);
        assert!(mid[0] > 150 && mid[0] < 246, "linear-light edge on dark glass: {mid:?}");
        // dark ink on light glass: the edge is lifted towards the ink rather than washing out
        let mut frame = Frame::new(3, 1);
        frame.buffers_mut().0.fill(0x00f0_f0f2);
        draw_label_at(&mut frame, &label, (0, 0), [20, 20, 24]);
        assert_eq!(frame.rgb(2, 0), [20, 20, 24]);
        let mid = frame.rgb(1, 0);
        assert!(mid[0] < 200 && mid[0] > 20, "edge on light glass: {mid:?}");
        // round trip through the tables keeps every sRGB value
        let luts = gamma_luts();
        for v in 0..=255u8 {
            assert_eq!(luts.to_srgb[usize::from(luts.to_linear[usize::from(v)])], v);
        }
    }
}
