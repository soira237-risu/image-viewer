//! Floating Acrylic-style HUD drawn directly onto the CPU frame (`Frame`).
//!
//! Zero GPU driver overhead: only the small bounding boxes of the floating capsule and side
//! navigation arrows are blurred (two-pass separable box blur for a frosted-glass backdrop),
//! tinted with WinUI 3 Acrylic colours (dark or light, following the theme), edged with a subtle
//! 1 px border and top highlight and anti-aliased through signed distance fields. Any pixel
//! touched clears the frame's HDR layer so the HUD stays legible above HDR highlights as well.

use crate::raster::{Frame, Label};

/// Interactive buttons exposed by the floating HUD.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HudAction {
    Prev,
    Next,
    RotateCw,
    ToggleFit,
    ToggleEditPanel,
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
            && r.contains(x, y)
        {
            return Some(HudAction::Prev);
        }
        if let Some(r) = self.next_arrow
            && r.contains(x, y)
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
            || self.prev_arrow.is_some_and(|r| r.contains(x, y))
            || self.next_arrow.is_some_and(|r| r.contains(x, y))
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

/// The colours of one Acrylic look. A tint is a colour with its opacity (0..=255) over the
/// blurred backdrop.
struct Style {
    /// The side arrows at rest, hovered and pressed.
    arrow: [([u8; 3], u32); 3],
    capsule: ([u8; 3], u32),
    /// The 1 px edge: its colour and opacity, plus more opacity towards the top (top-lit).
    edge: ([u8; 3], f32, f32),
    /// A white highlight just inside the top edge (the light look's specular rim), its opacity.
    highlight: f32,
    /// Darkening of the drop shadow at its strongest (0..=255).
    shadow: f32,
    text: [u8; 3],
    icon: [u8; 3],
    icon_hot: [u8; 3],
    hover_fill: ([u8; 3], u32),
    pressed_fill: ([u8; 3], u32),
    separator: ([u8; 3], u32),
    badge: [u8; 3],
}

/// WinUI 3 dark Acrylic: smoky glass, white text and icons, a faint top-lit white edge.
const DARK_STYLE: Style = Style {
    arrow: [([28, 28, 32], 178), ([44, 44, 52], 198), ([54, 54, 62], 210)],
    capsule: ([26, 26, 30], 194),
    edge: ([255, 255, 255], 34.0, 28.0),
    highlight: 0.0,
    shadow: 95.0,
    text: [236, 236, 240],
    icon: [218, 218, 224],
    icon_hot: [255, 255, 255],
    hover_fill: ([255, 255, 255], 36),
    pressed_fill: ([42, 120, 214], 150),
    separator: ([255, 255, 255], 38),
    badge: [226, 122, 24],
};

/// WinUI 3 light Acrylic: bright frosted white glass, a dark hairline edge with a white top
/// highlight, charcoal text and icons, a gentle shadow.
const LIGHT_STYLE: Style = Style {
    arrow: [([249, 249, 249], 206), ([240, 240, 242], 218), ([228, 228, 232], 228)],
    capsule: ([250, 250, 250], 212),
    edge: ([0, 0, 0], 30.0, 0.0),
    highlight: 150.0,
    shadow: 60.0,
    text: [26, 26, 28],
    icon: [44, 44, 50],
    icon_hot: [14, 14, 18],
    hover_fill: ([0, 0, 0], 20),
    pressed_fill: ([0, 95, 184], 56),
    separator: ([0, 0, 0], 34),
    badge: [242, 140, 28],
};

fn style(dark: bool) -> &'static Style {
    if dark { &DARK_STYLE } else { &LIGHT_STYLE }
}

fn px(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}

/// Computes the HUD geometry for `input`.
pub fn layout(input: &HudInput<'_>) -> HudLayout {
    let (vw, vh) = (input.viewport.0 as i32, input.viewport.1 as i32);
    let dpi = input.dpi.max(96);
    let s = |v: i32| px(v, dpi);
    let mut out = HudLayout::default();

    // Side navigation arrows: centred vertically when the window is wide enough
    if input.can_navigate && vw >= s(320) && vh >= s(180) {
        let aw = s(36);
        let ah = s(52);
        let margin = s(16);
        let ay = (vh - ah) / 2;
        out.prev_arrow = Some(HudRect { x: margin, y: ay, w: aw, h: ah });
        out.next_arrow = Some(HudRect { x: vw - margin - aw, y: ay, w: aw, h: ah });
    }

    // Bottom floating capsule
    let pad_x = s(14);
    let gap = s(8);
    let btn_size = s(28);
    let btn_gap = s(4);
    let actions = [HudAction::RotateCw, HudAction::ToggleFit, HudAction::ToggleEditPanel, HudAction::Settings];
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
    let blur_r = s(6).clamp(3, 14) as usize;

    // 1. Side navigation arrows
    for (action, rect) in
        [layout.prev_arrow.map(|r| (HudAction::Prev, r)), layout.next_arrow.map(|r| (HudAction::Next, r))]
            .into_iter()
            .flatten()
    {
        let hovered = input.hovered == Some(action);
        let pressed = input.pressed == Some(action);
        let radius = s(10) as f32;
        let tint = st.arrow[if pressed { 2 } else { usize::from(hovered) }];
        draw_acrylic_panel(frame, rect, radius, blur_r, tint, st, dpi);
        let icon_col = if hovered || pressed { st.icon_hot } else { st.icon };
        draw_chevron(frame, rect, action == HudAction::Next, icon_col, dpi);
    }

    if layout.capsule.is_empty() {
        return;
    }

    // 2. Bottom Acrylic floating capsule
    let cap = layout.capsule;
    let radius = cap.h as f32 * 0.5;
    draw_acrylic_panel(frame, cap, radius, blur_r, st.capsule, st, dpi);

    // 3. Status label
    if let Some(label) = input.label {
        draw_label_at(frame, label, layout.label_pos, st.text);
    }

    // 4. HDR badge
    if let Some(badge) = layout.hdr_badge {
        draw_hdr_badge(frame, badge, st.badge, dpi);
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
        let icon_col = if hovered || pressed { st.icon_hot } else { st.icon };
        match action {
            HudAction::RotateCw => draw_rotate_icon(frame, rect, icon_col, dpi),
            HudAction::ToggleFit => draw_fit_icon(frame, rect, input.is_fitted, icon_col, dpi),
            HudAction::ToggleEditPanel => draw_sliders_icon(frame, rect, icon_col, dpi),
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
/// `st`'s 1 px edge and top highlight (WinUI 3 Acrylic signature).
fn draw_acrylic_panel(
    frame: &mut Frame,
    rect: HudRect,
    radius: f32,
    blur_r: usize,
    (tint, tint_alpha): ([u8; 3], u32),
    st: &Style,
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
                    let sa = (t * st.shadow) as u32;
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
                let (edge, edge_base, edge_top) = st.edge;
                let mix = |c: u32, to: u8, a: u32| (c * (255 - a) + u32::from(to) * a) / 255;
                if d > -1.45 {
                    let border_cov = (1.0 - (d + 0.5).abs()).clamp(0.0, 1.0);
                    let ba = (((edge_base + edge_top * top_factor) * border_cov) as u32).min(255);
                    fr = mix(fr, edge[0], ba);
                    fg = mix(fg, edge[1], ba);
                    fb = mix(fb, edge[2], ba);
                }
                // A white specular rim just inside the top edge
                if st.highlight > 0.0 && d > -2.6 && d < -0.4 {
                    let rim_cov = (1.0 - (d + 1.5).abs()).clamp(0.0, 1.0);
                    let ha = ((st.highlight * top_factor * rim_cov) as u32).min(255);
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

fn draw_label_at(frame: &mut Frame, label: &Label, pos: (i32, i32), col: [u8; 3]) {
    let (fw, fh) = (frame.width() as i32, frame.height() as i32);
    let (lw, lh) = (label.width as i32, label.height as i32);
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
            let a = u32::from(label.coverage[lrow + gx as usize]);
            if a > 0 {
                blend_pixel(pixels, &mut hdr, frow + x as usize, col, a);
            }
        }
    }
}

/// Draws a warm amber-orange rounded "HDR" pill in `colour` with crisp dark vector strokes.
fn draw_hdr_badge(frame: &mut Frame, rect: HudRect, colour: [u8; 3], dpi: u32) {
    let radius = px(5, dpi) as f32;
    draw_rounded_fill(frame, rect, radius, colour, 235);
    // Crisp vector strokes for "H D R" inside the badge
    let stroke = (px(1, dpi) as f32 * 0.72).max(0.65);
    let x0 = rect.x as f32 + rect.w as f32 * 0.17;
    let y0 = rect.y as f32 + rect.h as f32 * 0.27;
    let gh = rect.h as f32 * 0.46;
    let gw = rect.w as f32 * 0.17;
    let step = rect.w as f32 * 0.245;
    let ink = [20, 16, 12];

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
    let dy = px(7, dpi) as f32;
    let hw = (px(1, dpi) as f32 * 0.9).max(0.85);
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
        assert_eq!(lay.buttons.len(), 4);

        let prev = lay.prev_arrow.unwrap();
        assert_eq!(lay.hit_test(f64::from(prev.x + 5), f64::from(prev.y + 5)), Some(HudAction::Prev));
        let next = lay.next_arrow.unwrap();
        assert_eq!(lay.hit_test(f64::from(next.x + 5), f64::from(next.y + 5)), Some(HudAction::Next));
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
        // Inside the Acrylic capsule: darkened & tinted, not solid black, and HDR layer cleared
        let cx = (lay.capsule.x + lay.capsule.w / 2) as u32;
        let cy = (lay.capsule.y + lay.capsule.h / 2) as u32;
        let mid = frame.rgb(cx, cy);
        assert!(mid[0] < 160 && mid[0] > 30, "expected frosted tinted pixel, got {mid:?}");
        let mut scrgb = vec![[0u16; 4]; 480];
        frame.scrgb_into(cy as usize..cy as usize + 1, &mut scrgb);
        // If HDR had NOT been cleared, alpha would still be 0x3c00 with raw 0x3c00 RGB (1.0),
        // whereas SDR-blended pixels carry srgb_decode(mid) * 2.5 != 1.0
        assert_ne!(scrgb[cx as usize], [0x3c00; 4], "HUD must override HDR layer");
    }

    /// The capsule over a uniform backdrop `back`, drawn in the dark or light look: the frame,
    /// the layout and where the label is.
    fn drawn_over(back: u32, dark: bool) -> (Frame, HudLayout) {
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
            pressed: None,
            dark,
        };
        let lay = layout(&input);
        draw(&mut frame, &lay, &input);
        (frame, lay)
    }

    fn luma(p: [u8; 3]) -> u32 {
        (u32::from(p[0]) * 2126 + u32::from(p[1]) * 7152 + u32::from(p[2]) * 722) / 10000
    }

    /// Light Acrylic is bright frosted glass with dark, readable text even over a dark canvas;
    /// dark Acrylic is smoky glass with light text even over a bright one. Both clear the HDR
    /// layer under them and leave the rest of the frame alone.
    #[test]
    fn light_and_dark_acrylic_keep_text_readable() {
        let dark_canvas = 0x001a_1a1c;
        let bright_canvas = 0x00f0_f0f0;
        for (back, dark) in [(dark_canvas, false), (bright_canvas, false), (dark_canvas, true), (bright_canvas, true)] {
            let (frame, lay) = drawn_over(back, dark);
            let at = format!("dark {dark} over {back:06x}");
            assert_eq!(frame.rgb(4, 4), [(back >> 16) as u8, (back >> 8) as u8, back as u8], "{at}: outside");
            // the glass between the label and the separator, away from the edge
            let glass = frame.rgb((lay.sep_x - 3) as u32, (lay.capsule.y + lay.capsule.h / 2) as u32);
            // a pixel of the (fully covered) label
            let text = frame.rgb((lay.label_pos.0 + 20) as u32, (lay.label_pos.1 + 6) as u32);
            if dark {
                assert!(luma(glass) < 100, "{at}: smoky glass, got {glass:?}");
                assert!(luma(text) > 200, "{at}: light text, got {text:?}");
            } else {
                assert!(luma(glass) > 190, "{at}: frosted white glass, got {glass:?}");
                assert!(luma(text) < 50, "{at}: charcoal text, got {text:?}");
            }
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
}
