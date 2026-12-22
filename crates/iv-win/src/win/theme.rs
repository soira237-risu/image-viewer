//! The look of the viewer's own windows (settings, edit panel, image info, help, batch
//! conversion), matching the viewer: the palette of its design system in dark or light
//! ([`ThemeMode`]), title bars to match, and every control drawn by the program in one shape (the
//! standard ones do not follow a dark palette, and each has a border of its own). Plain GDI and
//! documented messages: `WM_CTLCOLOR*` for labels and fields, `NM_CUSTOMDRAW` for buttons, check
//! boxes, sliders and list rows (common controls 6, which the program's manifest asks for),
//! `WM_DRAWITEM` for the rows of drop-down lists, and a subclass painting the tab strip. The
//! frames of fields and lists are in [`super::fields`], the shapes themselves in [`super::paint`].
//! Only scroll bars take a theme of Windows' (`DarkMode_Explorer` in the dark palette).
//!
//! A window asks [`message`] first for everything its controls send it, so a control looks the
//! same in all of them.
//!
//! The palette in use is kept per thread (every window lives on the UI thread) and can change
//! while windows are open: [`set_mode`] or [`refresh_system`] picks it, then each window calls
//! [`refresh_window`] to take it on.
//!
//! In high contrast mode none of this applies: the system colours the user chose are used.

use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_MAINWINDOW, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateFontIndirectW, CreateSolidBrush, DC_BRUSH, DT_CENTER, DT_END_ELLIPSIS, DT_HIDEPREFIX,
    DT_LEFT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FillRect, GetStockObject, GetWindowDC, HBRUSH, HDC,
    HFONT, HGDIOBJ, InvalidateRect, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RedrawWindow, ReleaseDC,
    SelectObject, SetBkColor, SetBkMode, SetDCBrushColor, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Controls::{
    BST_CHECKED, CDDS_PREPAINT, CDIS_DISABLED, CDIS_FOCUS, CDIS_HOT, CDIS_SELECTED, CDRF_DODEFAULT, CDRF_SKIPDEFAULT,
    DRAWITEMSTRUCT, NM_CUSTOMDRAW, NMCUSTOMDRAW, NMCUSTOMDRAW_DRAW_STATE_FLAGS, NMHDR, NMLVCUSTOMDRAW, ODS_DISABLED,
    ODS_GRAYED, ODS_HOTLIGHT, ODS_INACTIVE, ODS_NOACCEL, ODS_SELECTED, ODT_COMBOBOX, TBM_GETRANGEMAX, TBM_GETRANGEMIN,
    TCHITTESTINFO, TCIF_TEXT, TCITEMW, TCM_GETCURSEL, TCM_GETITEMCOUNT, TCM_GETITEMRECT, TCM_GETITEMW, TCM_HITTEST,
    WM_MOUSELEAVE,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi, SystemParametersInfoForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, GetFocus, IsWindowEnabled};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BS_AUTOCHECKBOX, BS_CHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, BS_TYPEMASK, EnumChildWindows,
    GCLP_HBRBACKGROUND, GWL_STYLE, GWLP_USERDATA, GetClassNameW, GetClientRect, GetMenu, GetMenuBarInfo,
    GetMenuItemInfoW, GetWindowLongPtrW, GetWindowLongW, GetWindowRect, GetWindowTextW, HMENU, MENUBARINFO,
    MENUITEMINFOW, MIIM_STRING, NONCLIENTMETRICSW, OBJID_MENU, SM_CXMENUCHECK, SPI_GETHIGHCONTRAST,
    SPI_GETNONCLIENTMETRICS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageW, SetClassLongPtrW, SetWindowLongPtrW,
    SystemParametersInfoW, WM_CAPTURECHANGED, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC,
    WM_DRAWITEM, WM_ENABLE, WM_ERASEBKGND, WM_GETFONT, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NOTIFY, WM_PAINT, WM_SETFOCUS,
};
use windows::core::{BOOL, PCSTR, PCWSTR, PWSTR, w};

use super::paint::{self, Ink};
use super::{controls, fields};
use crate::settings::ThemeMode;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// `from` moved `permille` thousandths of the way to `to`, channel by channel (both `0x00BBGGRR`),
/// rounded to the nearest step.
const fn mix(from: u32, to: u32, permille: i32) -> u32 {
    let mut out = 0;
    let mut shift = 0;
    while shift < 24 {
        let a = (from >> shift & 0xff) as i32;
        let b = (to >> shift & 0xff) as i32;
        let d = (b - a) * permille;
        let v = a + (d + if d < 0 { -500 } else { 500 }) / 1000;
        out |= (v as u32) << shift;
        shift += 8;
    }
    out
}

/// The colours of one look, as `0x00BBGGRR` like `COLORREF`: the tokens of the viewer's design
/// system (named in backticks below). A look is set by three seeds, its `neutral`, its `ink` and
/// its accent: every grey is a step from the neutral towards the ink, so the ladder keeps its
/// order in both looks, and what is drawn in the accent is the accent or a mix of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// `surface`: the window's background (and its title bar).
    pub window: u32,
    /// `paper`, the neutral itself: edit fields, lists, an empty check box. A step below the
    /// window, so a place to type or pick reads as sunk into it.
    pub field: u32,
    /// `surface-2`: a push button at rest, the cards of the image info window. A step above the
    /// window.
    pub button: u32,
    /// A button, check box or menu bar title under the pointer.
    pub button_hot: u32,
    /// A button held down, an open menu bar title.
    pub button_pressed: u32,
    /// `line`: outlines of buttons and fields, the lines between the parts of a window. Firm
    /// enough to be seen one pixel wide.
    pub border: u32,
    /// `ink`.
    pub text: u32,
    /// `muted`: text beside or under other text: hints, units, the values of sliders, column
    /// titles, the tabs not chosen.
    pub muted: u32,
    /// `faint`: text of controls that are turned off, the labels of the info window's cards, the
    /// outline of an empty check box.
    pub text_dim: u32,
    /// `danger-ink`: text saying that something failed.
    pub danger: u32,
    /// `accent`: a ticked box, slider fills and the ring of a slider thumb, the frame of the
    /// focused control, the button of what a window is for.
    pub accent: u32,
    /// `accent-hover`: that button and the ring of a slider thumb under the pointer. A tenth of
    /// the way to white in the dark look and to black in the light one, so it stands out from
    /// the window either way.
    pub accent_light: u32,
    /// `accent-soft`: what is chosen, a tab or a row of a list, and a switch that is on. The
    /// accent at a low strength over the window, mixed here because GDI has no alpha.
    pub accent_soft: u32,
    /// Unfilled rail of a slider or a progress bar.
    pub track: u32,
    /// `on-accent`: what is drawn on the accent, the tick of a ticked box or a button's text.
    pub on_accent: u32,
}

const DARK_NEUTRAL: u32 = rgb(17, 17, 19);
const DARK_INK: u32 = rgb(232, 232, 234);
/// A warm orange: the one colour of the dark look.
const DARK_ACCENT: u32 = rgb(235, 149, 80);

/// The dark look: near-black neutrals and an orange accent. The window is one step lighter than
/// the neutral (and than the viewer's default background, 26, 26, 28), so the two stay apart when
/// a window sits on top of the viewer.
pub const DARK: Palette = Palette {
    window: mix(DARK_NEUTRAL, DARK_INK, 45),
    field: DARK_NEUTRAL,
    button: mix(DARK_NEUTRAL, DARK_INK, 95),
    button_hot: mix(DARK_NEUTRAL, DARK_INK, 140),
    button_pressed: mix(DARK_NEUTRAL, DARK_INK, 185),
    border: mix(DARK_NEUTRAL, DARK_INK, 180),
    text: DARK_INK,
    muted: rgb(169, 169, 171),
    text_dim: rgb(139, 139, 141),
    danger: rgb(214, 162, 156),
    accent: DARK_ACCENT,
    accent_light: mix(DARK_ACCENT, rgb(255, 255, 255), 100),
    accent_soft: mix(mix(DARK_NEUTRAL, DARK_INK, 45), DARK_ACCENT, 180),
    track: mix(DARK_NEUTRAL, DARK_INK, 200),
    on_accent: rgb(0, 0, 0),
};

const LIGHT_NEUTRAL: u32 = rgb(248, 248, 249);
const LIGHT_INK: u32 = rgb(25, 25, 27);
/// The blue of the application icon's sky, deep enough to carry white text.
const LIGHT_ACCENT: u32 = rgb(34, 89, 201);

/// The light look: near-white neutrals, near-black text and a sky-blue accent. The steps run the
/// same way as in the dark look, towards the ink: the window is a little darker than the fields.
pub const LIGHT: Palette = Palette {
    window: mix(LIGHT_NEUTRAL, LIGHT_INK, 35),
    field: LIGHT_NEUTRAL,
    button: mix(LIGHT_NEUTRAL, LIGHT_INK, 80),
    button_hot: mix(LIGHT_NEUTRAL, LIGHT_INK, 125),
    button_pressed: mix(LIGHT_NEUTRAL, LIGHT_INK, 170),
    border: mix(LIGHT_NEUTRAL, LIGHT_INK, 200),
    text: LIGHT_INK,
    muted: rgb(87, 87, 88),
    text_dim: rgb(115, 115, 117),
    danger: rgb(126, 68, 62),
    accent: LIGHT_ACCENT,
    accent_light: mix(LIGHT_ACCENT, rgb(0, 0, 0), 100),
    accent_soft: mix(mix(LIGHT_NEUTRAL, LIGHT_INK, 35), LIGHT_ACCENT, 130),
    track: mix(LIGHT_NEUTRAL, LIGHT_INK, 250),
    on_accent: rgb(255, 255, 255),
};

thread_local! {
    /// The theme setting in effect.
    static MODE: Cell<ThemeMode> = const { Cell::new(ThemeMode::System) };
    /// Whether the dark palette is the one in use (what [`MODE`] comes to).
    static DARK_ACTIVE: Cell<bool> = const { Cell::new(true) };
    static WINDOW_BRUSH_DARK: Cell<isize> = const { Cell::new(0) };
    static WINDOW_BRUSH_LIGHT: Cell<isize> = const { Cell::new(0) };
    static FIELD_BRUSH_DARK: Cell<isize> = const { Cell::new(0) };
    static FIELD_BRUSH_LIGHT: Cell<isize> = const { Cell::new(0) };
    /// Cached menu-bar font and the DPI it was created for (`WM_UAHDRAWMENUITEM`).
    static MENU_FONT: Cell<(u32, isize)> = const { Cell::new((0, 0)) };
    /// The tab strip the pointer was last over, and the title it is on (-1: none).
    static HOT_TAB: Cell<(isize, i32)> = const { Cell::new((0, -1)) };
    /// The slider whose thumb is under the pointer (0: none).
    static HOT_SLIDER: Cell<isize> = const { Cell::new(0) };
}

/// Whether Windows' apps are set to dark (Settings > Personalisation > Colours > "Choose your
/// app mode"): `AppsUseLightTheme` 0 under `HKCU\...\Themes\Personalize`. Dark when it cannot be
/// read (older Windows, a policy hiding it), as the viewer always was.
pub fn system_prefers_dark() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let e = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    !(e == ERROR_SUCCESS && value != 0)
}

/// Whether `mode` comes to the dark palette, `system_dark` being Windows' app mode.
pub fn resolve(mode: ThemeMode, system_dark: bool) -> bool {
    match mode {
        ThemeMode::System => system_dark,
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
    }
}

fn set_dark(dark: bool) -> bool {
    DARK_ACTIVE.with(|d| d.replace(dark)) != dark
}

/// Uses the theme setting `mode` from now on; `true` when that changes the palette (open windows
/// then need [`refresh_window`]).
pub fn set_mode(mode: ThemeMode) -> bool {
    MODE.with(|m| m.set(mode));
    let system = mode == ThemeMode::System && system_prefers_dark();
    set_dark(resolve(mode, system))
}

/// Reads Windows' app mode again (it broadcasts `WM_SETTINGCHANGE` "ImmersiveColorSet" when it
/// changes); `true` when the theme follows it and the palette changed.
pub fn refresh_system() -> bool {
    MODE.with(Cell::get) == ThemeMode::System && set_dark(system_prefers_dark())
}

/// Whether the dark palette is in use.
pub fn is_dark() -> bool {
    DARK_ACTIVE.with(Cell::get)
}

/// The palette in use.
pub fn palette() -> Palette {
    if is_dark() { DARK } else { LIGHT }
}

/// A brush of `c`, made once per thread and kept for the life of the program (one per palette
/// colour, so switching back and forth never makes more).
fn brush(cell: &'static std::thread::LocalKey<Cell<isize>>, c: u32) -> HBRUSH {
    cell.with(|b| {
        if b.get() == 0 {
            b.set(unsafe { CreateSolidBrush(COLORREF(c)) }.0 as isize);
        }
        HBRUSH(b.get() as *mut _)
    })
}

/// The windows' background brush in the palette in use.
pub fn window_brush() -> HBRUSH {
    if is_dark() { brush(&WINDOW_BRUSH_DARK, DARK.window) } else { brush(&WINDOW_BRUSH_LIGHT, LIGHT.window) }
}

/// The fields' background brush in the palette in use.
pub fn field_brush() -> HBRUSH {
    if is_dark() { brush(&FIELD_BRUSH_DARK, DARK.field) } else { brush(&FIELD_BRUSH_LIGHT, LIGHT.field) }
}

/// `HIGHCONTRASTW` (declared here: the `Win32_UI_Accessibility` feature would bring in far more).
#[repr(C)]
struct HighContrast {
    size: u32,
    flags: u32,
    scheme: PWSTR,
}

/// Whether the viewer's look applies: not in high contrast mode, whose colours the user chose.
pub fn enabled() -> bool {
    let mut hc = HighContrast { size: size_of::<HighContrast>() as u32, flags: 0, scheme: PWSTR::null() };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.size,
            Some((&mut hc as *mut HighContrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    // HCF_HIGHCONTRASTON
    !(ok.is_ok() && hc.flags & 1 != 0)
}

/// Windows 11 DWM backdrop requested for a window's frame. Ignored silently on Windows 10.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backdrop {
    /// Main image window: rounded corners, caption tinted by [`set_caption_colour`].
    Main,
    /// Persistent auxiliary windows (settings, batch conversion): Mica frame backdrop.
    Mica,
    /// Transient floating windows (edit panel, shortcut help): Acrylic frame backdrop.
    Acrylic,
}

/// `DWMWA_COLOR_NONE`: no window border at all (Windows 11; for `DWMWA_BORDER_COLOR`).
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

fn set_attribute<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: &T) {
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, attribute, (value as *const T).cast(), size_of::<T>() as u32);
    }
}

/// Applies the palette's Windows 11 chrome to `hwnd`: dark or light title bar (its text and
/// caption buttons), rounded corners, no bright DWM border rim (`DWMWA_COLOR_NONE`, letting
/// Windows' drop shadow separate floating windows without a light/white outline) and the Mica
/// frame backdrop for auxiliary windows. The auxiliary windows' title bars take the window colour,
/// so title bar and client area are one surface without a seam, and their class background follows
/// the palette. The main window's title bar is [`set_caption_colour`]'s. Safe on Windows 10:
/// unsupported attributes return an error that is ignored.
pub fn style_window(hwnd: HWND, backdrop: Backdrop) {
    let p = palette();
    set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &i32::from(is_dark()));
    set_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND.0);
    // Suppress the 1 logical-px DWM border stroke on every window (main and auxiliary alike):
    // setting `p.border` drew a bright rim around dark floating windows (`batch`, `panel`,
    // `settings`, `help`, `meta`), while Windows 11's drop shadow still separates them cleanly.
    set_attribute(hwnd, DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE);
    let kind = match backdrop {
        Backdrop::Main => None,
        // Both persistent and transient auxiliary windows paint an opaque GDI client and solid
        // caption colour; `DWMSBT_TRANSIENTWINDOW` (Acrylic) only leaks a bright grey tint into
        // the non-client border, whereas `DWMSBT_MAINWINDOW` (Mica) matches the dark/light window.
        Backdrop::Mica | Backdrop::Acrylic => Some(DWMSBT_MAINWINDOW.0),
    };
    if let Some(kind) = kind {
        set_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &kind);
        set_attribute(hwnd, DWMWA_CAPTION_COLOR, &p.window);
        unsafe {
            SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, window_brush().0 as isize);
        }
    }
}

/// Relative luminance (WCAG) of an sRGB colour.
pub fn luminance(rgb: [u8; 3]) -> f64 {
    let lin = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.039_28 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * lin(rgb[0]) + 0.7152 * lin(rgb[1]) + 0.0722 * lin(rgb[2])
}

/// Whether white text reads better than black on `rgb` (the higher WCAG contrast).
pub fn wants_light_text(rgb: [u8; 3]) -> bool {
    let l = luminance(rgb) + 0.05;
    // white: 1.05 / l, black: l / 0.05
    1.05 * 0.05 >= l * l
}

/// Tints `hwnd`'s title bar to an sRGB `[r, g, b]` colour (the main window's, to match the
/// canvas), and makes its text and caption buttons white or black, whichever reads on it, so
/// they stay readable on any background the user picks (Windows 11; ignored on Windows 10).
/// The window gets no 1 px border (`DWMWA_COLOR_NONE`), so no light rim frames a dark canvas.
pub fn set_caption_colour(hwnd: HWND, rgb: [u8; 3]) {
    let c: u32 = u32::from(rgb[0]) | (u32::from(rgb[1]) << 8) | (u32::from(rgb[2]) << 16);
    set_attribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &i32::from(wants_light_text(rgb)));
    set_attribute(hwnd, DWMWA_CAPTION_COLOR, &c);
    set_attribute(hwnd, DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE);
}

/// Whether a `WM_SETTINGCHANGE`'s `lp` says Windows' colours changed ("ImmersiveColorSet",
/// sent when the app mode switches between dark and light).
pub fn is_colour_set_change(lp: LPARAM) -> bool {
    if lp.0 == 0 {
        return false;
    }
    // SAFETY: WM_SETTINGCHANGE's lp is NULL or a NUL-terminated string
    let area = PCWSTR(lp.0 as *const u16);
    String::from_utf16_lossy(unsafe { area.as_wide() }) == "ImmersiveColorSet"
}

/// Sets the process's Win32 menus (context menus, the menu bar's drop-downs) to `mode` with
/// uxtheme's `SetPreferredAppMode` (1 AllowDark: as Windows' app mode, 2 ForceDark,
/// 3 ForceLight) and `FlushMenuThemes`, on Windows 10 1903+ / Windows 11. Loaded from System32
/// only and silently ignored on older builds or in high contrast mode.
pub fn apply_menu_theme(mode: ThemeMode) {
    if !enabled() {
        return;
    }
    let app_mode = match mode {
        ThemeMode::System => 1,
        ThemeMode::Dark => 2,
        ThemeMode::Light => 3,
    };
    unsafe {
        let Ok(module) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return;
        };
        if let Some(p) = GetProcAddress(module, PCSTR(135usize as *const u8)) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(p);
            let _ = set_mode(app_mode);
        }
        if let Some(p) = GetProcAddress(module, PCSTR(136usize as *const u8)) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(p);
            flush();
        }
    }
}

/// Undocumented Windows 10/11 User-Assisted Header (UAH) messages sent by `DefWindowProcW` to
/// draw a top-level window's menu bar (`SetMenu`). `SetPreferredAppMode` themes pop-up drop-downs,
/// but `DefWindowProcW` always paints the menu bar strip light unless these messages are handled.
const WM_UAHDRAWMENU: u32 = 0x0091;
const WM_UAHDRAWMENUITEM: u32 = 0x0092;

#[repr(C)]
struct UahMenu {
    hmenu: HMENU,
    hdc: HDC,
    dw_flags: u32,
}

#[repr(C)]
struct UahMenuItem {
    i_position: i32,
    _metrics: [u32; 8],
    _popup_metrics: [u32; 5],
}

#[repr(C)]
struct UahDrawMenuItem {
    dis: DRAWITEMSTRUCT,
    um: UahMenu,
    umi: UahMenuItem,
}

/// The system menu-bar font at `dpi`, cached per thread and replaced only when the DPI changes.
fn menu_font(dpi: u32) -> HFONT {
    MENU_FONT.with(|cell| {
        let (cached_dpi, cached_font) = cell.get();
        if cached_dpi == dpi && cached_font != 0 {
            return HFONT(cached_font as *mut _);
        }
        let mut m = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
        let ok = unsafe {
            SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                m.cbSize,
                Some((&mut m as *mut NONCLIENTMETRICSW).cast()),
                0,
                dpi,
            )
        };
        if ok.is_err() {
            return HFONT::default();
        }
        let font = unsafe { CreateFontIndirectW(&m.lfMenuFont) };
        if !font.is_invalid() {
            if cached_font != 0 {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(cached_font as *mut _));
                }
            }
            cell.set((dpi, font.0 as isize));
        }
        font
    })
}

/// Colours for a menu-bar item from its `DRAWITEMSTRUCT::itemState` flags: `(back, text)`.
fn menu_bar_item_colours(state: u32, p: Palette) -> (u32, u32) {
    let selected = state & ODS_SELECTED.0 != 0;
    let hot = state & ODS_HOTLIGHT.0 != 0;
    let dimmed = state & (ODS_INACTIVE.0 | ODS_GRAYED.0 | ODS_DISABLED.0) != 0;
    let back = if selected {
        p.button_pressed
    } else if hot {
        p.button_hot
    } else {
        p.window
    };
    let text = if dimmed { p.text_dim } else { p.text };
    (back, text)
}

/// Handles `WM_UAHDRAWMENU` / `WM_UAHDRAWMENUITEM` to paint the main window's menu bar in the
/// palette in use. In high contrast mode, returns `None` so Windows paints its native menu bar
/// unchanged.
pub fn menu_bar_message(hwnd: HWND, msg: u32, _wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg != WM_UAHDRAWMENU && msg != WM_UAHDRAWMENUITEM {
        return None;
    }
    if !enabled() || lp.0 == 0 {
        return None;
    }
    let p = palette();
    match msg {
        WM_UAHDRAWMENU => unsafe {
            let um = &*(lp.0 as *const UahMenu);
            let mut mbi = MENUBARINFO { cbSize: size_of::<MENUBARINFO>() as u32, ..Default::default() };
            let mut rc_win = RECT::default();
            if GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut mbi).is_err() || GetWindowRect(hwnd, &mut rc_win).is_err() {
                return None;
            }
            let mut origin = POINT::default();
            let bottom = if ClientToScreen(hwnd, &mut origin).as_bool() {
                (origin.y - rc_win.top).max(mbi.rcBar.bottom - rc_win.top)
            } else {
                mbi.rcBar.bottom - rc_win.top
            };
            let rc = RECT {
                left: mbi.rcBar.left - rc_win.left,
                top: mbi.rcBar.top - rc_win.top,
                right: mbi.rcBar.right - rc_win.left,
                bottom,
            };
            FillRect(um.hdc, &rc, window_brush());
            Some(LRESULT(0))
        },
        WM_UAHDRAWMENUITEM => unsafe {
            let udmi = &*(lp.0 as *const UahDrawMenuItem);
            let mut buf = [0u16; 128];
            let mut mii = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_STRING,
                dwTypeData: PWSTR(buf.as_mut_ptr()),
                cch: buf.len() as u32,
                ..Default::default()
            };
            if GetMenuItemInfoW(udmi.um.hmenu, udmi.umi.i_position as u32, true, &mut mii).is_err() {
                return None;
            }
            let len = (mii.cch as usize).min(buf.len());
            let state = udmi.dis.itemState.0;
            let (back, text) = menu_bar_item_colours(state, p);
            let hdc = udmi.um.hdc;
            paint::fill(hdc, &udmi.dis.rcItem, back);
            let font = menu_font(dpi_of(hwnd));
            let old_font = (!font.is_invalid()).then(|| SelectObject(hdc, HGDIOBJ(font.0)));
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, COLORREF(text));
            let mut flags = DT_CENTER | DT_SINGLELINE | DT_VCENTER;
            if state & ODS_NOACCEL.0 != 0 {
                flags |= DT_HIDEPREFIX;
            }
            let mut rc = udmi.dis.rcItem;
            DrawTextW(hdc, &mut buf[..len], &mut rc, flags);
            if let Some(old) = old_font {
                SelectObject(hdc, old);
            }
            Some(LRESULT(0))
        },
        _ => None,
    }
}

/// Paints over the bright 1-logical-pixel separator line `DefWindowProcW` draws directly below
/// a visible menu bar during `WM_NCPAINT` and `WM_NCACTIVATE`.
pub fn paint_menu_bar_bottom_line(hwnd: HWND) {
    if !enabled() {
        return;
    }
    unsafe {
        if GetMenu(hwnd).is_invalid() {
            return;
        }
        let mut rc_win = RECT::default();
        let mut mbi = MENUBARINFO { cbSize: size_of::<MENUBARINFO>() as u32, ..Default::default() };
        let mut origin = POINT::default();
        if GetWindowRect(hwnd, &mut rc_win).is_err()
            || GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut mbi).is_err()
            || !ClientToScreen(hwnd, &mut origin).as_bool()
        {
            return;
        }
        let top = mbi.rcBar.bottom - rc_win.top;
        let bottom = (origin.y - rc_win.top).max(top + 1);
        let line = RECT { left: mbi.rcBar.left - rc_win.left, top, right: mbi.rcBar.right - rc_win.left, bottom };
        let hdc = GetWindowDC(Some(hwnd));
        if !hdc.is_invalid() {
            FillRect(hdc, &line, window_brush());
            ReleaseDC(Some(hwnd), hdc);
        }
    }
}

/// What a control is for, where its class does not say. Kept in the control itself (its
/// `GWLP_USERDATA`, which Windows leaves to the program), so whoever draws it can ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(isize)]
pub enum Role {
    /// A button, label or box like any other.
    Plain = 0,
    /// The button of what the window is for, filled with the accent: one in a window.
    Primary = 1,
    /// A button that switches something, while it is on.
    On = 2,
    /// A label beside or under another: a hint, a unit, a value.
    Muted = 3,
    /// An empty label drawn as a line between two parts of a window.
    Line = 4,
}

/// Gives a control its [`Role`] (repainting it when that is new).
pub fn set_role(hwnd: HWND, role: Role) {
    unsafe {
        if SetWindowLongPtrW(hwnd, GWLP_USERDATA, role as isize) != role as isize {
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }
}

fn role_of(hwnd: HWND) -> Role {
    match unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } {
        1 => Role::Primary,
        2 => Role::On,
        3 => Role::Muted,
        4 => Role::Line,
        _ => Role::Plain,
    }
}

/// How many controls of the window `hwnd` are its [`Role::Primary`].
#[cfg(test)]
pub fn primaries(hwnd: HWND) -> usize {
    use windows::Win32::UI::WindowsAndMessaging::{GW_CHILD, GW_HWNDNEXT, GetWindow};
    let mut next = unsafe { GetWindow(hwnd, GW_CHILD) }.ok();
    let mut found = 0;
    while let Some(h) = next {
        found += usize::from(role_of(h) == Role::Primary);
        next = unsafe { GetWindow(h, GW_HWNDNEXT) }.ok();
    }
    found
}

/// The DPI `hwnd` is shown at.
pub fn dpi_of(hwnd: HWND) -> u32 {
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

/// Whether `hwnd` is of the window class `name` (ASCII, in any case).
fn is_class(hwnd: HWND, name: &str) -> bool {
    let mut class = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
    n == name.len()
        && class[..n].iter().zip(name.bytes()).all(|(a, b)| u8::try_from(*a).is_ok_and(|a| a.eq_ignore_ascii_case(&b)))
}

/// Whether `hwnd` is a button control (push button or check box).
#[cfg(test)]
pub fn is_button(hwnd: HWND) -> bool {
    is_class(hwnd, "button")
}

/// Whether `hwnd` is a trackbar (slider).
#[cfg(test)]
pub fn is_trackbar(hwnd: HWND) -> bool {
    is_class(hwnd, "msctls_trackbar32")
}

unsafe extern "system" fn retheme_child(child: HWND, _: LPARAM) -> BOOL {
    match () {
        _ if is_class(child, "edit") => fields::theme_scroll_bars(child),
        _ if is_class(child, "combobox") => fields::theme_combo(child),
        _ if is_class(child, "syslistview32") => fields::theme_list_view(child),
        _ => {}
    }
    BOOL(1)
}

/// Brings an open window of the viewer's look into the palette in use (after [`set_mode`] or
/// [`refresh_system`] changed it): its chrome and background, the colours of its lists and
/// scroll bars, and a repaint of all of it, frames included.
pub fn refresh_window(hwnd: HWND, backdrop: Backdrop) {
    if hwnd.is_invalid() {
        return;
    }
    style_window(hwnd, backdrop);
    unsafe {
        let _ = EnumChildWindows(Some(hwnd), Some(retheme_child), LPARAM(0));
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_FRAME);
    }
}

/// Answers what a window of the viewer's look is asked by its controls: their colours
/// (`WM_CTLCOLOR*`), the drawing of buttons, check boxes, sliders and list rows
/// (`NM_CUSTOMDRAW`) and the rows of drop-down lists (`WM_DRAWITEM`). `None`: some other message,
/// left to the window. Every window's procedure asks here first, so a control looks the same
/// wherever it is.
pub fn message(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    match msg {
        WM_DRAWITEM => {
            // SAFETY: WM_DRAWITEM carries a DRAWITEMSTRUCT
            let kind = unsafe { &*(lp.0 as *const DRAWITEMSTRUCT) }.CtlType;
            // SAFETY: as above, from a combo box
            (kind == ODT_COMBOBOX).then(|| unsafe { fields::draw_combo_item(lp) })
        }
        WM_NOTIFY => {
            // SAFETY: WM_NOTIFY carries an NMHDR
            let header = unsafe { &*(lp.0 as *const NMHDR) };
            if header.code != NM_CUSTOMDRAW {
                return None;
            }
            // SAFETY: an NM_CUSTOMDRAW notification carries an NMCUSTOMDRAW, a list view's an
            // NMLVCUSTOMDRAW
            match header.hwndFrom {
                h if is_class(h, "button") => unsafe { custom_draw_button(lp) },
                h if is_class(h, "syslistview32") => {
                    Some(fields::list_row(unsafe { &*(lp.0 as *const NMLVCUSTOMDRAW) }, None))
                }
                _ => None,
            }
        }
        _ => ctl_color(msg, wp, lp),
    }
}

/// The answer to a `WM_CTLCOLOR*` message from a child: the palette's text on the window's
/// background (labels, check boxes) or on the field colour (edit fields, drop-down lists).
/// `None` for other messages.
fn ctl_color(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(msg, WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX) {
        return None;
    }
    let hdc = HDC(wp.0 as *mut _);
    let child = HWND(lp.0 as *mut _);
    let enabled = unsafe { IsWindowEnabled(child) }.as_bool();
    let role = if msg == WM_CTLCOLORSTATIC { role_of(child) } else { Role::Plain };
    let p = palette();
    if role == Role::Line {
        unsafe { SetDCBrushColor(hdc, COLORREF(p.border)) };
        return Some(LRESULT(unsafe { GetStockObject(DC_BRUSH) }.0 as isize));
    }
    let text = match () {
        _ if !enabled => p.text_dim,
        _ if role == Role::Muted => p.muted,
        _ => p.text,
    };
    // a field that only shows its text asks as a label does
    let field = matches!(msg, WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX) || enabled && is_class(child, "edit");
    let (back, brush) = if field { (p.field, field_brush()) } else { (p.window, window_brush()) };
    unsafe {
        SetTextColor(hdc, COLORREF(text));
        SetBkColor(hdc, COLORREF(back));
    }
    Some(LRESULT(brush.0 as isize))
}

/// The window text of `hwnd`.
fn text_of(hwnd: HWND) -> Vec<u16> {
    let mut buf = vec![0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    buf.truncate(n);
    buf
}

/// Draws `text` in `r` with the control's font.
fn draw_text(hdc: HDC, hwnd: HWND, text: &mut [u16], r: &mut RECT, colour: u32, centre: bool) {
    unsafe {
        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
        let old = (font.0 != 0).then(|| SelectObject(hdc, HGDIOBJ(font.0 as *mut _)));
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(colour));
        let align = if centre { DT_CENTER } else { DT_LEFT };
        DrawTextW(hdc, text, r, align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        if let Some(old) = old {
            SelectObject(hdc, old);
        }
    }
}

/// How a push button is drawn: its face, its outline and its text.
fn button_colours(p: Palette, role: Role, state: NMCUSTOMDRAW_DRAW_STATE_FLAGS) -> (u32, u32, u32) {
    let (hot, pressed) = (state.contains(CDIS_HOT), state.contains(CDIS_SELECTED));
    match role {
        _ if state.contains(CDIS_DISABLED) => (p.window, p.border, p.text_dim),
        Role::Primary => {
            let fill = if hot && !pressed { p.accent_light } else { p.accent };
            (fill, fill, p.on_accent)
        }
        Role::On if !hot && !pressed => (p.accent_soft, p.accent, p.text),
        _ if pressed => (p.button_pressed, p.border, p.text),
        _ if hot => (p.button_hot, if role == Role::On { p.accent } else { p.border }, p.text),
        _ => (p.button, p.border, p.text),
    }
}

/// The outline of a control with the focus: the accent, or the ink around what is filled with
/// the accent.
fn focus_line(p: Palette, fill: u32) -> u32 {
    if fill == p.accent || fill == p.accent_light { p.text } else { p.accent }
}

/// Draws a push button or a check box in the palette in use, answering its `NM_CUSTOMDRAW`; other
/// buttons and other drawing stages are left to Windows (`None`).
///
/// # Safety
/// `lp` is the `NMCUSTOMDRAW` of an `NM_CUSTOMDRAW` notification.
unsafe fn custom_draw_button(lp: LPARAM) -> Option<LRESULT> {
    let cd = unsafe { &*(lp.0 as *const NMCUSTOMDRAW) };
    if cd.dwDrawStage != CDDS_PREPAINT {
        return Some(LRESULT(CDRF_DODEFAULT as isize));
    }
    let hwnd = cd.hdr.hwndFrom;
    let kind = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } & BS_TYPEMASK;
    let state = cd.uItemState;
    let (disabled, focused) = (state.contains(CDIS_DISABLED), state.contains(CDIS_FOCUS));
    let dpi = dpi_of(hwnd);
    let px = |v: i32| controls::scale(v, dpi);
    let hdc = cd.hdc;
    let rc = cd.rc;
    let p = palette();
    let mut text = text_of(hwnd);
    match kind {
        k if k == BS_PUSHBUTTON || k == BS_DEFPUSHBUTTON => {
            let (fill, line, ink) = button_colours(p, role_of(hwnd), state);
            let line = if focused { focus_line(p, fill) } else { line };
            let width = if focused { px(2) } else { px(1).max(1) };
            paint::rounded(hdc, &rc, px(fields::RADIUS), Ink { under: p.window, fill, line, width });
            let mut r = rc;
            draw_text(hdc, hwnd, &mut text, &mut r, ink, true);
        }
        k if k == BS_AUTOCHECKBOX || k == BS_CHECKBOX => {
            paint::fill(hdc, &rc, p.window);
            let checked = unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None) }.0 as u32 == BST_CHECKED.0;
            let hot = state.contains(CDIS_HOT) || state.contains(CDIS_SELECTED);
            // the box is as wide as Windows' own, so labels keep the room they had
            let side = unsafe { GetSystemMetricsForDpi(SM_CXMENUCHECK, dpi) }.max(px(13));
            let top = rc.top + (rc.bottom - rc.top - side + 1) / 2;
            let bx = RECT { left: rc.left, top, right: rc.left + side - 1, bottom: top + side - 1 };
            let (fill, line) = match () {
                _ if disabled => (p.window, p.border),
                _ if checked && hot => (p.accent_light, p.accent_light),
                _ if checked => (p.accent, p.accent),
                _ if hot => (p.button_hot, p.text_dim),
                _ => (p.field, p.text_dim),
            };
            let line = if focused { focus_line(p, fill) } else { line };
            let width = if focused { px(2) } else { px(1).max(1) };
            paint::rounded(hdc, &bx, px(4), Ink { under: p.window, fill, line, width });
            if checked {
                let inner = RECT {
                    left: bx.left + px(2),
                    top: bx.top + px(2),
                    right: bx.right - px(2),
                    bottom: bx.bottom - px(2),
                };
                let (w, h) = ((inner.right - inner.left) as f32, (inner.bottom - inner.top) as f32);
                let tick = [(0.14, 0.52), (0.40, 0.77), (0.86, 0.24)].map(|(x, y)| (w * x, h * y));
                let ink = if disabled { p.text_dim } else { p.on_accent };
                paint::stroke(hdc, &inner, fill, ink, 1.7 * dpi as f32 / 96.0, &tick);
            }
            let mut r = RECT { left: rc.left + side + px(5), ..rc };
            draw_text(hdc, hwnd, &mut text, &mut r, if disabled { p.text_dim } else { p.text }, false);
        }
        _ => return Some(LRESULT(CDRF_DODEFAULT as isize)),
    }
    Some(LRESULT(CDRF_SKIPDEFAULT as isize))
}

/// Draws a trackbar in the palette in use from then on: a thin rounded rail with an accent fill
/// (from zero on signed ranges like -100..100, or from the left end on positive ranges) and a
/// circular thumb, the field colour ringed in the accent.
///
/// The control still does everything but the drawing. Letting it draw too, with its parts handed
/// over by `NM_CUSTOMDRAW`, left traces of every thumb a drag passed: it repaints only its own
/// narrow thumb, and wipes only the strip its own thumb runs in. Here every paint is of the whole
/// control, from its background up, in a buffer.
pub fn slider(bar: HWND) {
    unsafe {
        let _ = SetWindowSubclass(bar, Some(slider_proc), 3, 0);
    }
}

unsafe extern "system" fn slider_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let key = hwnd.0 as isize;
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => return fields::paint_whole(hwnd, |hdc, client| paint_slider(hwnd, hdc, client)),
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let mut client = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut client);
            }
            let rail = Rail::of(hwnd, &client);
            let (x, y) = (i32::from(lp.0 as i16), i32::from((lp.0 >> 16) as i16));
            let over = (x - rail.at).pow(2) + (y - rail.middle).pow(2) <= rail.radius.pow(2);
            let now = if msg == WM_MOUSEMOVE && over { key } else { 0 };
            if HOT_SLIDER.replace(now) != now {
                if now != 0 {
                    fields::track_leave(hwnd);
                }
                fields::repaint(hwnd);
            }
        }
        _ => {}
    }
    let out = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    if matches!(msg, WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_CAPTURECHANGED) {
        fields::repaint(hwnd);
    }
    out
}

/// Where a slider's rail and thumb are drawn, in its client pixels. The rail lies
/// [`controls::RAIL_INSET`] inside the control and halfway down it, and the thumb stays within
/// its ends: the control's own places for them follow its idea of a thumb, and stand off the
/// middle.
struct Rail {
    left: i32,
    right: i32,
    middle: i32,
    /// The thumb's radius and the middle of it.
    radius: i32,
    at: i32,
    /// Where the accent fill starts: zero when the range has both signs, or the left end.
    from: i32,
}

impl Rail {
    fn of(bar: HWND, client: &RECT) -> Self {
        let px = |v: i32| controls::scale(v, dpi_of(bar));
        let (inset, radius) = (px(controls::RAIL_INSET), px(8).max(6));
        let (left, right) = (client.left + inset, client.right - inset);
        let min = unsafe { SendMessageW(bar, TBM_GETRANGEMIN, None, None) }.0 as i32;
        let max = unsafe { SendMessageW(bar, TBM_GETRANGEMAX, None, None) }.0 as i32;
        let x_of = |v: i32| {
            let way = f64::from((right - left - 2 * radius).max(0));
            let part = f64::from(v.clamp(min, max.max(min)) - min) / f64::from((max - min).max(1));
            left + radius + (part * way).round() as i32
        };
        let from = if min < 0 && max > 0 { x_of(0) } else { left };
        Self { left, right, middle: client.bottom / 2, radius, at: x_of(controls::trackbar_get(bar)), from }
    }
}

fn paint_slider(bar: HWND, hdc: HDC, client: &RECT) {
    let p = palette();
    let px = |v: i32| controls::scale(v, dpi_of(bar));
    let enabled = unsafe { IsWindowEnabled(bar) }.as_bool();
    let Rail { left, right, middle, radius, at, from } = Rail::of(bar, client);
    paint::fill(hdc, client, p.window);

    let half = px(2).max(2);
    let rail = RECT { left, top: middle - half, right, bottom: middle + half };
    let pill = |c: u32| paint::rounded(hdc, &rail, half, Ink { under: p.window, fill: c, line: c, width: 0 });
    pill(p.track);
    let fill = if enabled { p.accent } else { p.text_dim };
    paint::between(hdc, &rail, from.min(at), from.max(at), || pill(fill));

    let disc = |radius: i32, ink: Ink| {
        let r = RECT { left: at - radius, top: middle - radius, right: at + radius, bottom: middle + radius };
        paint::rounded(hdc, &r, radius, ink);
    };
    // the focus is a halo around the thumb
    let mut under = p.window;
    if enabled && unsafe { GetFocus() } == bar {
        disc(radius + px(3), Ink { under, fill: p.accent_soft, line: p.accent_soft, width: 0 });
        under = p.accent_soft;
    }
    // the ring changes under the pointer and while the thumb is held
    let active = HOT_SLIDER.get() == bar.0 as isize || unsafe { GetCapture() } == bar;
    let line = match () {
        _ if !enabled => p.text_dim,
        _ if active => p.accent_light,
        _ => p.accent,
    };
    disc(radius, Ink { under, fill: if enabled { p.field } else { p.window }, line, width: px(2).max(2) });
}

/// Stops `bar` repainting whole ([`slider`]); whether it did. (Asking without taking it off is
/// `GetWindowSubclass`, which the common controls a test runs with do not export by name.)
#[cfg(test)]
pub fn take_whole_slider(bar: HWND) -> bool {
    unsafe { windows::Win32::UI::Shell::RemoveWindowSubclass(bar, Some(slider_proc), 3) }.as_bool()
}

/// Paints a tab control's strip in the palette in use from then on: every title on the window's
/// background, the chosen one on a rounded patch of the soft accent, outlined in the accent
/// while the strip has the keyboard focus, and the one under the pointer on a patch like a
/// button's.
pub fn tab_strip(tabs: HWND) {
    unsafe {
        let _ = SetWindowSubclass(tabs, Some(tabs_proc), 1, 0);
    }
}

/// The title at the point a mouse message's `lp` names (-1: none).
fn tab_at(tabs: HWND, lp: LPARAM) -> i32 {
    let pt = POINT { x: i32::from(lp.0 as i16), y: i32::from((lp.0 >> 16) as i16) };
    let mut hit = TCHITTESTINFO { pt, ..Default::default() };
    unsafe { SendMessageW(tabs, TCM_HITTEST, None, Some(LPARAM(&mut hit as *mut _ as isize))).0 as i32 }
}

unsafe extern "system" fn tabs_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => return fields::paint_whole(hwnd, |hdc, client| paint_tabs(hwnd, hdc, client)),
        WM_MOUSEMOVE | WM_MOUSELEAVE => {
            let hot = if msg == WM_MOUSEMOVE { tab_at(hwnd, lp) } else { -1 };
            let now = (hwnd.0 as isize, hot);
            if HOT_TAB.replace(now) != now {
                if hot >= 0 {
                    fields::track_leave(hwnd);
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn paint_tabs(tabs: HWND, hdc: HDC, client: &RECT) {
    let dpi = dpi_of(tabs);
    let px = |v: i32| controls::scale(v, dpi);
    let p = palette();
    paint::fill(hdc, client, p.window);
    let count = unsafe { SendMessageW(tabs, TCM_GETITEMCOUNT, None, None) }.0.max(0) as usize;
    let current = unsafe { SendMessageW(tabs, TCM_GETCURSEL, None, None) }.0;
    let focused = unsafe { GetFocus() } == tabs;
    let (hot_strip, hot) = HOT_TAB.get();
    // the line under the strip
    let line = px(1).max(1);
    paint::fill(hdc, &RECT { top: client.bottom - line, ..*client }, p.border);
    for i in 0..count {
        let mut r = RECT::default();
        let mut buf = [0u16; 128];
        let mut item = TCITEMW {
            mask: TCIF_TEXT,
            pszText: PWSTR(buf.as_mut_ptr()),
            cchTextMax: buf.len() as i32,
            ..Default::default()
        };
        unsafe {
            SendMessageW(tabs, TCM_GETITEMRECT, Some(WPARAM(i)), Some(LPARAM(&mut r as *mut RECT as isize)));
            SendMessageW(tabs, TCM_GETITEMW, Some(WPARAM(i)), Some(LPARAM(&mut item as *mut TCITEMW as isize)));
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let chosen = i as isize == current;
        let pointed = hot_strip == tabs.0 as isize && hot == i as i32;
        // a patch per title, a little apart, the first flush with the strip's left end
        let left = if i == 0 { client.left } else { r.left };
        let mut patch = RECT { left, top: client.top, right: r.right - px(2), bottom: client.bottom - line - px(5) };
        if chosen || pointed {
            let fill = if chosen { p.accent_soft } else { p.button };
            let (line, width) = if chosen && focused { (p.accent, px(2)) } else { (fill, 0) };
            paint::rounded(hdc, &patch, px(fields::RADIUS), Ink { under: p.window, fill, line, width });
        }
        let colour = if chosen || pointed { p.text } else { p.muted };
        draw_text(hdc, tabs, &mut buf[..len], &mut patch, colour, true);
    }
}

#[cfg(test)]
mod tests {
    use super::super::controls::Builder;
    use super::super::surface::Host;
    use super::*;

    /// Relative luminance (WCAG) of a `0x00BBGGRR` colour.
    fn lum(c: u32) -> f64 {
        luminance([c as u8, (c >> 8) as u8, (c >> 16) as u8])
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (l1, l2) = (lum(a), lum(b));
        (l1.max(l2) + 0.05) / (l1.min(l2) + 0.05)
    }

    /// Text is readable on everything it is drawn on, in both palettes (WCAG AA: 4.5:1 for
    /// normal text, 3:1 for the dimmed text of controls that are off, the accent marks and the
    /// boxes' outlines).
    #[test]
    fn colours_keep_readable_contrast() {
        for (name, p) in [("dark", DARK), ("light", LIGHT)] {
            for back in [p.window, p.field, p.button, p.button_hot, p.button_pressed, p.accent_soft] {
                let c = contrast(p.text, back);
                assert!(c >= 4.5, "{name}: text on {back:06x}: {c:.2}");
            }
            for (what, c) in [("muted", p.muted), ("danger", p.danger)] {
                for back in [p.window, p.field, p.button, p.accent_soft] {
                    let c = contrast(c, back);
                    assert!(c >= 4.5, "{name}: {what} text on {back:06x}: {c:.2}");
                }
            }
            assert!(contrast(p.text, p.muted) >= 1.3, "{name}: a hint steps back from the text beside it");
            // the labels of the info window's cards stay dim under the pointer
            for back in [p.window, p.field, p.button, p.button_hot] {
                let c = contrast(p.text_dim, back);
                assert!(c >= 3.0, "{name}: dim text on {back:06x}: {c:.2}");
            }
            for face in [p.accent, p.accent_light] {
                assert!(contrast(p.on_accent, face) >= 4.5, "{name}: the text of the primary button");
            }
            assert!(contrast(p.text_dim, p.window) >= 3.0, "{name}: the outline of an empty check box");
            assert!(contrast(p.text, p.accent) >= 1.8, "{name}: the focus around what is filled with the accent");
            assert!(contrast(p.accent, p.window) >= 3.0, "{name}: the accent line on the window");
            assert!(contrast(p.accent, p.field) >= 3.0, "{name}: the ring of a slider thumb on its disc");
            assert!(contrast(p.accent_light, p.window) >= 4.5, "{name}: the hovered slider thumb");
            assert!(contrast(p.track, p.window) >= 1.3, "{name}: the slider rail stands out from the window");
            assert!(contrast(p.border, p.window) >= 1.3, "{name}: button outlines show");
            assert!(contrast(p.field, p.window) >= 1.02, "{name}: fields stand apart from the window");
            assert!(contrast(p.button, p.window) >= 1.02, "{name}: buttons stand apart from the window");
            assert!(contrast(p.accent_soft, p.window) >= 1.1, "{name}: the chosen tab stands apart from the strip");
        }
        // the dark window stays apart from the viewer's default background behind it
        let viewer = rgb(26, 26, 28);
        assert!(lum(DARK.window) > lum(viewer));
        // the two looks really are dark and light
        assert!(lum(DARK.window) < 0.05 && lum(LIGHT.window) > 0.8);
        assert!(lum(DARK.track) > lum(DARK.window) && lum(LIGHT.track) < lum(LIGHT.window));
    }

    /// The palettes are the design system's tokens: the seeds as written there, and every other
    /// colour a step from them, in the same order in both looks.
    #[test]
    fn the_palettes_are_the_design_tokens() {
        assert_eq!(mix(rgb(0, 0, 0), rgb(255, 255, 255), 0), rgb(0, 0, 0));
        assert_eq!(mix(rgb(0, 0, 0), rgb(255, 255, 255), 1000), rgb(255, 255, 255));
        assert_eq!(mix(rgb(0, 0, 0), rgb(255, 255, 255), 500), rgb(128, 128, 128));
        assert_eq!(mix(rgb(255, 255, 255), rgb(0, 0, 0), 500), rgb(127, 127, 127));
        // each channel on its own
        assert_eq!(mix(rgb(10, 200, 30), rgb(110, 100, 30), 250), rgb(35, 175, 30));

        // dark: #111113 paper, #1b1b1d surface, #252527 surface-2, #e8e8ea ink, #eb9550 accent
        assert_eq!((DARK.field, DARK.window, DARK.button), (rgb(17, 17, 19), rgb(27, 27, 29), rgb(37, 37, 39)));
        assert_eq!((DARK.text, DARK.text_dim), (rgb(232, 232, 234), rgb(139, 139, 141)));
        assert_eq!((DARK.muted, DARK.danger), (rgb(169, 169, 171), rgb(214, 162, 156)));
        assert_eq!((DARK.accent, DARK.accent_light), (rgb(235, 149, 80), rgb(237, 160, 98)));
        assert_eq!((DARK.accent_soft, DARK.on_accent), (rgb(64, 49, 38), rgb(0, 0, 0)));
        assert_eq!((DARK.button_hot, DARK.button_pressed), (rgb(47, 47, 49), rgb(57, 57, 59)));
        assert_eq!((DARK.border, DARK.track), (rgb(56, 56, 58), rgb(60, 60, 62)));
        // light: #f8f8f9 paper, #f0f0f1 surface, #e6e6e7 surface-2, #19191b ink, #2259c9 accent
        assert_eq!(
            (LIGHT.field, LIGHT.window, LIGHT.button),
            (rgb(248, 248, 249), rgb(240, 240, 241), rgb(230, 230, 231))
        );
        assert_eq!((LIGHT.text, LIGHT.text_dim), (rgb(25, 25, 27), rgb(115, 115, 117)));
        assert_eq!((LIGHT.muted, LIGHT.danger), (rgb(87, 87, 88), rgb(126, 68, 62)));
        assert_eq!((LIGHT.accent, LIGHT.accent_light), (rgb(34, 89, 201), rgb(31, 80, 181)));
        assert_eq!((LIGHT.accent_soft, LIGHT.on_accent), (rgb(213, 220, 236), rgb(255, 255, 255)));
        assert_eq!((LIGHT.button_hot, LIGHT.button_pressed), (rgb(220, 220, 221), rgb(210, 210, 211)));
        assert_eq!((LIGHT.border, LIGHT.track), (rgb(203, 203, 205), rgb(192, 192, 193)));

        // the ladder: field, window, button, hovered, held, each a step nearer the text
        for (name, p) in [("dark", DARK), ("light", LIGHT)] {
            let steps = [p.field, p.window, p.button, p.button_hot, p.button_pressed].map(|c| contrast(c, p.text));
            assert!(steps.windows(2).all(|w| w[0] > w[1]), "{name}: {steps:?}");
        }
    }

    #[test]
    fn only_a_colour_set_change_counts() {
        let area = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let colours = area("ImmersiveColorSet");
        let other = area("intl");
        assert!(is_colour_set_change(LPARAM(colours.as_ptr() as isize)));
        assert!(!is_colour_set_change(LPARAM(other.as_ptr() as isize)));
        assert!(!is_colour_set_change(LPARAM(0)));
    }

    #[test]
    fn the_mode_picks_the_palette() {
        assert!(resolve(ThemeMode::Dark, false) && resolve(ThemeMode::Dark, true));
        assert!(!resolve(ThemeMode::Light, false) && !resolve(ThemeMode::Light, true));
        assert!(resolve(ThemeMode::System, true) && !resolve(ThemeMode::System, false));

        // per thread: this test's switching does not reach other tests
        assert!(!set_mode(ThemeMode::Dark) || is_dark());
        assert!(is_dark() && palette() == DARK);
        assert!(set_mode(ThemeMode::Light), "dark to light is a change");
        assert!(!is_dark() && palette() == LIGHT);
        assert!(!set_mode(ThemeMode::Light), "the same palette again is no change");
        assert!(!refresh_system(), "a chosen theme does not follow Windows");
        let system = system_prefers_dark();
        assert_eq!(set_mode(ThemeMode::System), system, "light to the system's");
        assert_eq!(is_dark(), system);
        assert!(!refresh_system(), "Windows has not changed since");

        // one brush per palette colour, kept: switching back and forth makes no new ones
        set_mode(ThemeMode::Dark);
        let (dark_window, dark_field) = (window_brush(), field_brush());
        set_mode(ThemeMode::Light);
        let (light_window, light_field) = (window_brush(), field_brush());
        assert_ne!(dark_window, light_window);
        assert_ne!(dark_field, light_field);
        set_mode(ThemeMode::Dark);
        assert_eq!((window_brush(), field_brush()), (dark_window, dark_field));
        set_mode(ThemeMode::Light);
        assert_eq!((window_brush(), field_brush()), (light_window, light_field));
        set_mode(ThemeMode::Dark);
    }

    /// The main window's title bar text and buttons are white on dark canvases and black on
    /// light ones, whichever has more contrast.
    #[test]
    fn caption_text_follows_the_background() {
        for dark in [[0, 0, 0], [26, 26, 28], [60, 60, 60], [0, 0, 255], [120, 40, 40]] {
            assert!(wants_light_text(dark), "{dark:?}");
        }
        for light in [[255, 255, 255], [243, 243, 243], [200, 200, 200], [255, 255, 0], [0, 255, 0]] {
            assert!(!wants_light_text(light), "{light:?}");
        }
        // at the turning point both choices read about as well
        for v in 0..=255u8 {
            let c = [v, v, v];
            let l = luminance(c) + 0.05;
            let (white, black) = (1.05 / l, l / 0.05);
            assert_eq!(wants_light_text(c), white >= black, "{v}");
        }
    }

    #[test]
    fn uah_menu_bar_layout_and_item_colours() {
        assert_eq!(std::mem::offset_of!(UahDrawMenuItem, dis), 0);
        assert_eq!(std::mem::offset_of!(UahDrawMenuItem, um), size_of::<DRAWITEMSTRUCT>());
        assert_eq!(std::mem::offset_of!(UahDrawMenuItem, umi), size_of::<DRAWITEMSTRUCT>() + size_of::<UahMenu>());
        assert_eq!(std::mem::offset_of!(UahMenuItem, i_position), 0);

        assert_eq!(menu_bar_item_colours(0, DARK), (DARK.window, DARK.text));
        assert_eq!(menu_bar_item_colours(ODS_HOTLIGHT.0, DARK), (DARK.button_hot, DARK.text));
        assert_eq!(menu_bar_item_colours(ODS_SELECTED.0, DARK), (DARK.button_pressed, DARK.text));
        assert_eq!(menu_bar_item_colours(ODS_INACTIVE.0, DARK), (DARK.window, DARK.text_dim));
        assert_eq!(menu_bar_item_colours(ODS_GRAYED.0 | ODS_HOTLIGHT.0, DARK), (DARK.button_hot, DARK.text_dim));
    }

    /// Moving a slider leaves nothing of where it was: after a walk across the range, the way a
    /// drag moves it, its surface is what painting all of it afresh gives. (The control asks for
    /// its own narrow thumb only; the accent fill and the round thumb reach outside it.)
    #[test]
    fn a_moved_slider_leaves_no_trail() {
        let accent = palette().accent;
        for (from, to) in [(90, 20), (10, 80), (100, 0), (0, 100)] {
            let host = Host::new(360, 48);
            let b = Builder::new(host.0, 96, true);
            let bar = b.slider(16, 8, 328, 1).expect("slider");
            controls::trackbar_init(bar, 0, 100, 10);
            controls::trackbar_set(bar, from);
            host.settle();
            host.repaint(bar);
            let steps: Vec<i32> = if from > to { (to..from).rev().collect() } else { (from + 1..=to).collect() };
            for v in steps {
                controls::trackbar_set(bar, v);
                host.settle();
            }
            let seen = host.read(bar);
            host.repaint(bar);
            let fresh = host.read(bar);

            // the surface is the slider as drawn: the accent ends with the thumb
            let drawn = fresh.columns(accent);
            assert!(!drawn.is_empty(), "the slider did not paint on its surface");
            let end = 4 + (328 - 16) * to as usize / 100 + 16;
            assert!(drawn.last().unwrap().abs_diff(end) <= 2, "{from} to {to}: accent up to {drawn:?}, not {end}");
            let stale = seen.at.iter().zip(&fresh.at).filter(|(a, b)| a != b).count();
            assert_eq!(stale, 0, "{from} to {to}: {stale} pixels left behind, accent in {:?}", seen.columns(accent));
        }
    }

    /// A slider's rail runs from edge to edge of the room it was given and halfway down its row,
    /// with the thumb inside its ends, so it lines up with the buttons and the text around it.
    #[test]
    fn a_slider_lines_up_with_what_is_around_it() {
        for (value, at_left) in [(0, true), (100, false)] {
            let host = Host::new(360, 48);
            let b = Builder::new(host.0, 96, true);
            let bar = b.slider(16, 8, 328, 1).expect("slider");
            controls::trackbar_init(bar, 0, 100, 10);
            controls::trackbar_set(bar, value);
            host.settle();
            host.repaint(bar);
            let seen = host.read(bar);
            let inked: Vec<usize> = (0..seen.width)
                .filter(|x| seen.at.iter().skip(*x).step_by(seen.width).any(|p| *p != DARK.window))
                .collect();
            // the control starts four units before its room
            assert_eq!((inked[0], inked[inked.len() - 1]), (4, 4 + 328 - 1), "at {value}");
            let ring = seen.columns(palette().accent);
            assert_eq!(ring[0] < 100, value == 0 || !at_left, "at {value}: {ring:?}");
            let rows = seen.rows(palette().accent);
            assert_eq!(rows[0] + rows[rows.len() - 1], 26 - 1, "at {value}: the thumb is off the middle: {rows:?}");
        }
    }
}
