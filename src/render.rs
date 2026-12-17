use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::process::Command;
use std::ptr;

use fontdue::{Font, FontSettings};

use crate::pdf::RenderedPage;

const FALLBACK_TTF: &[u8] = include_bytes!("fallback.ttf");

pub const PAGE_BG_LIGHT: u32 = 0xFFFFFFFF;
pub const PAGE_BG_DARK: u32 = 0xFF1E1F22;

const DARK_BG: (f32, f32, f32) = (30.0 / 255.0, 31.0 / 255.0, 34.0 / 255.0);
const DARK_FG: (f32, f32, f32) = (220.0 / 255.0, 223.0 / 255.0, 228.0 / 255.0);
const DARK_L_MIN: f32 = 31.0 / 255.0;
const DARK_L_MAX: f32 = 223.0 / 255.0;

#[inline]
fn dark_ink_weight(l: f32) -> f32 {
    1.0 - l.clamp(0.0, 1.0).powf(1.4)
}

#[inline]
fn dark_gray_u32(v: u8) -> u32 {
    let t = dark_ink_weight(v as f32 / 255.0);
    let r = ((DARK_BG.0 + (DARK_FG.0 - DARK_BG.0) * t) * 255.0).round() as u32;
    let g = ((DARK_BG.1 + (DARK_FG.1 - DARK_BG.1) * t) * 255.0).round() as u32;
    let b = ((DARK_BG.2 + (DARK_FG.2 - DARK_BG.2) * t) * 255.0).round() as u32;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

fn build_dark_gray_lut() -> [u32; 256] {
    let mut lut = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        lut[i] = dark_gray_u32(i as u8);
        i += 1;
    }
    lut
}

#[inline]
fn recolor_dark_rgb(r: u8, g: u8, b: u8, gray_lut: &[u32; 256]) -> u32 {
    if r == g && g == b {
        return gray_lut[r as usize];
    }
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let l = 0.5 * (max + min);

    let h = if max == rf {
        (gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }
    } else if max == gf {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };

    let l2 = DARK_L_MIN + (DARK_L_MAX - DARK_L_MIN) * dark_ink_weight(l);
    let max_c = 1.0 - (2.0 * l2 - 1.0).abs();
    let c = d.min(max_c) * 0.88;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = l2 - 0.5 * c;

    let (r1, g1, b1) = match h as u8 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };

    let ro = ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    let go = ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    let bo = ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    0xFF00_0000 | (ro << 16) | (go << 8) | bo
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorScheme {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub bg: Rgb,
    pub fg: Rgb,
    pub canvas_bg: u32,
    pub bar_bg: u32,
    pub bar_border: u32,
    pub bar_fg: u32,
    pub bar_muted: u32,
    pub bar_accent: u32,
}

#[inline(always)]
pub fn rgb_u32(c: Rgb) -> u32 {
    0xFF00_0000 | ((c.0 as u32) << 16) | ((c.1 as u32) << 8) | (c.2 as u32)
}

fn shift_rgb(c: Rgb, delta: i16) -> Rgb {
    Rgb(
        (c.0 as i16 + delta).clamp(0, 255) as u8,
        (c.1 as i16 + delta).clamp(0, 255) as u8,
        (c.2 as i16 + delta).clamp(0, 255) as u8,
    )
}

fn is_light(c: Rgb) -> bool {
    let luma = (c.0 as u32 * 299 + c.1 as u32 * 587 + c.2 as u32 * 114) / 1000;
    luma > 128
}

fn blend_rgb_50(a: Rgb, b: Rgb) -> Rgb {
    Rgb(
        ((a.0 as u16 + b.0 as u16) / 2) as u8,
        ((a.1 as u16 + b.1 as u16) / 2) as u8,
        ((a.2 as u16 + b.2 as u16) / 2) as u8,
    )
}

pub fn theme_for_scheme(scheme: ColorScheme) -> Theme {
    let (fg, bg) = match scheme {
        ColorScheme::Dark => (Rgb(235, 235, 235), Rgb(20, 22, 24)),
        ColorScheme::Light => (Rgb(28, 28, 28), Rgb(250, 250, 250)),
    };
    let light = is_light(bg);
    let bar_rgb = shift_rgb(bg, if light { -16 } else { 18 });
    let bar_border_rgb = shift_rgb(bar_rgb, if light { -22 } else { 20 });
    let canvas_rgb = if light { shift_rgb(bg, -20) } else { bg };
    let bar_muted_rgb = blend_rgb_50(fg, bar_rgb);
    let bar_accent_rgb = if light {
        Rgb(26, 95, 180)
    } else {
        Rgb(136, 192, 208)
    };
    Theme {
        bg,
        fg,
        canvas_bg: rgb_u32(canvas_rgb),
        bar_bg: rgb_u32(bar_rgb),
        bar_border: rgb_u32(bar_border_rgb),
        bar_fg: rgb_u32(fg),
        bar_muted: rgb_u32(bar_muted_rgb),
        bar_accent: rgb_u32(bar_accent_rgb),
    }
}

fn parse_gsettings_scheme(color_scheme: &str, gtk_theme: Option<&str>) -> Option<ColorScheme> {
    let cs = color_scheme.trim().trim_matches('\'');
    match cs {
        "prefer-dark" => Some(ColorScheme::Dark),
        "prefer-light" => Some(ColorScheme::Light),
        "default" => {
            if let Some(theme) = gtk_theme {
                let t = theme.trim().trim_matches('\'').to_ascii_lowercase();
                if t.ends_with("-dark") || t.ends_with(":dark") {
                    return Some(ColorScheme::Dark);
                }
            }
            Some(ColorScheme::Light)
        }
        _ => None,
    }
}

pub fn detect_color_scheme() -> ColorScheme {
    // 1. XDG Desktop Portal (works on KDE, GNOME, Sway/Hyprland portals)
    let mut portal_default = false;
    if let Ok(out) = Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply=literal",
            "--dest=org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings.Read",
            "string:org.freedesktop.appearance",
            "string:color-scheme",
        ])
        .output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        if s.contains("uint32 2") {
            return ColorScheme::Light;
        }
        if s.contains("uint32 1") {
            return ColorScheme::Dark;
        }
        if s.contains("uint32 0") {
            portal_default = true;
        }
    }

    // 2. GNOME gsettings fallback
    if let Some(cs) = gsettings_get("org.gnome.desktop.interface", "color-scheme") {
        let gtk_theme = if cs == "default" {
            gsettings_get("org.gnome.desktop.interface", "gtk-theme")
        } else {
            None
        };
        if let Some(scheme) = parse_gsettings_scheme(&cs, gtk_theme.as_deref()) {
            return scheme;
        }
    }

    if portal_default {
        ColorScheme::Light
    } else {
        ColorScheme::Dark
    }
}

pub struct ShmMemory {
    ptr: *mut u32,
    len_bytes: usize,
}

impl ShmMemory {
    pub fn allocate(width: usize, height: usize) -> Result<(Self, OwnedFd, usize), String> {
        let size = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .filter(|&n| n > 0 && n <= i32::MAX as usize)
            .ok_or_else(|| format!("Invalid Wayland dimensions {width}x{height}"))?;
        let stride = width * 4;
        let fd = unsafe { libc::memfd_create(c"vue-shm".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };

        if unsafe { libc::ftruncate(owned.as_fd().as_raw_fd(), size as libc::off_t) } < 0 {
            return Err(format!(
                "ftruncate failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                owned.as_fd().as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap failed: {}", std::io::Error::last_os_error()));
        }

        Ok((
            Self {
                ptr: ptr as *mut u32,
                len_bytes: size,
            },
            owned,
            stride,
        ))
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len_bytes / 4) }
    }
}

impl Drop for ShmMemory {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len_bytes > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len_bytes);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowButton {
    Minimize,
    Maximize,
    Close,
}

#[derive(Debug, Clone)]
pub struct DesktopUi {
    pub text_scale: f32,
    pub titlebar_font_px: f32,
    pub ui_font_path: Option<String>,
    pub buttons_left: Vec<WindowButton>,
    pub buttons_right: Vec<WindowButton>,
}

impl Default for DesktopUi {
    fn default() -> Self {
        Self {
            text_scale: 1.0,
            titlebar_font_px: 15.0,
            ui_font_path: None,
            buttons_left: Vec::new(),
            buttons_right: vec![
                WindowButton::Minimize,
                WindowButton::Maximize,
                WindowButton::Close,
            ],
        }
    }
}

fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    let out = Command::new("gsettings")
        .args(["get", schema, key])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim().trim_matches('\'').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_pango_font(desc: &str) -> (String, Option<f32>) {
    let mut tokens: Vec<&str> = desc.trim().trim_matches('\'').split_whitespace().collect();
    if tokens.is_empty() {
        return ("sans-serif".into(), None);
    }

    let pt = tokens
        .last()
        .and_then(|t| t.parse::<f32>().ok())
        .filter(|&v| v > 0.0);
    if pt.is_some() {
        tokens.pop();
    }

    let mut weight = None;
    let mut slant = None;
    while tokens.len() > 1 {
        let last = tokens.last().unwrap().to_ascii_lowercase();
        match last.as_str() {
            "thin" => weight = Some("thin"),
            "ultralight" | "extralight" => weight = Some("extralight"),
            "light" => weight = Some("light"),
            "book" | "regular" | "normal" => weight = Some("regular"),
            "medium" => weight = Some("medium"),
            "semibold" | "demibold" => weight = Some("semibold"),
            "bold" => weight = Some("bold"),
            "ultrabold" | "extrabold" => weight = Some("extrabold"),
            "heavy" | "black" => weight = Some("black"),
            "italic" => slant = Some("italic"),
            "oblique" => slant = Some("oblique"),
            "condensed" | "semicondensed" | "expanded" => {}
            _ => break,
        }
        tokens.pop();
    }

    let mut pattern = if tokens.is_empty() {
        "sans-serif".to_string()
    } else {
        tokens.join(" ")
    };
    if let Some(w) = weight {
        pattern.push_str(":weight=");
        pattern.push_str(w);
    }
    if let Some(s) = slant {
        pattern.push_str(":slant=");
        pattern.push_str(s);
    }
    (pattern, pt)
}

fn parse_button_layout(layout: &str) -> (Vec<WindowButton>, Vec<WindowButton>) {
    let parse_side = |s: &str| -> Vec<WindowButton> {
        let mut out = Vec::new();
        for tok in s.split(',') {
            let btn = match tok.trim() {
                "minimize" => Some(WindowButton::Minimize),
                "maximize" => Some(WindowButton::Maximize),
                "close" => Some(WindowButton::Close),
                _ => None,
            };
            if let Some(b) = btn
                && !out.contains(&b)
            {
                out.push(b);
            }
        }
        out
    };
    if let Some((left, right)) = layout.split_once(':') {
        (parse_side(left), parse_side(right))
    } else {
        (parse_side(layout), Vec::new())
    }
}

fn resolve_font_file(pattern: &str) -> Option<String> {
    let out = Command::new("fc-match")
        .args(["-f", "%{file}\n", pattern])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .to_string();
    (!path.is_empty()).then_some(path)
}

pub fn detect_desktop_ui() -> DesktopUi {
    let mut ui = DesktopUi::default();

    if let Some(raw) = gsettings_get("org.gnome.desktop.interface", "text-scaling-factor")
        && let Ok(val) = raw.parse::<f32>()
        && val.is_finite()
    {
        ui.text_scale = val.clamp(0.5, 3.0);
    }

    let font_desc = gsettings_get("org.gnome.desktop.wm.preferences", "titlebar-font")
        .or_else(|| gsettings_get("org.gnome.desktop.interface", "font-name"));
    let (pattern, pt) = match font_desc {
        Some(desc) => parse_pango_font(&desc),
        None => ("sans-serif:weight=bold".into(), Some(11.0)),
    };
    let pt = pt.unwrap_or(11.0);
    ui.titlebar_font_px = (pt * 96.0 / 72.0 * ui.text_scale).clamp(10.0, 48.0);
    ui.ui_font_path = resolve_font_file(&pattern);

    if let Some(layout) = gsettings_get("org.gnome.desktop.wm.preferences", "button-layout") {
        let (left, right) = parse_button_layout(&layout);
        if !left.is_empty() || !right.is_empty() {
            ui.buttons_left = left;
            ui.buttons_right = right;
        }
    }

    ui
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsdButton {
    Menu,
    Minimize,
    Maximize,
    Close,
}

impl From<WindowButton> for CsdButton {
    fn from(b: WindowButton) -> Self {
        match b {
            WindowButton::Minimize => Self::Minimize,
            WindowButton::Maximize => Self::Maximize,
            WindowButton::Close => Self::Close,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CsdLayout {
    pub buttons: Vec<(CsdButton, usize)>,
    pub left_end: usize,
    pub right_start: usize,
}

impl CsdLayout {
    pub fn compute(
        buf_w: usize,
        border_w: usize,
        btn_w: usize,
        left_cfg: &[WindowButton],
        right_cfg: &[WindowButton],
    ) -> Self {
        let mut buttons = Vec::new();
        if btn_w == 0 || buf_w <= border_w * 2 {
            return Self {
                buttons,
                left_end: border_w,
                right_start: buf_w.saturating_sub(border_w),
            };
        }

        let mut left_btns: Vec<CsdButton> = left_cfg.iter().copied().map(CsdButton::from).collect();
        let mut right_btns: Vec<CsdButton> =
            right_cfg.iter().copied().map(CsdButton::from).collect();
        if left_btns.is_empty() {
            left_btns.push(CsdButton::Menu);
        } else if right_btns.is_empty() {
            right_btns.push(CsdButton::Menu);
        } else {
            left_btns.push(CsdButton::Menu);
        }

        let inner_w = buf_w.saturating_sub(border_w * 2);
        let total_btns = left_btns.len() + right_btns.len();
        if inner_w < total_btns * btn_w {
            let x = border_w;
            if x + btn_w <= buf_w {
                buttons.push((CsdButton::Menu, x));
            }
            return Self {
                buttons,
                left_end: (border_w + btn_w).min(buf_w),
                right_start: buf_w.saturating_sub(border_w),
            };
        }

        let mut lx = border_w;
        for b in left_btns {
            buttons.push((b, lx));
            lx += btn_w;
        }
        let left_end = lx;

        let right_total = right_btns.len() * btn_w;
        let right_start = buf_w.saturating_sub(border_w + right_total);
        let mut rx = right_start;
        for b in right_btns {
            buttons.push((b, rx));
            rx += btn_w;
        }

        Self {
            buttons,
            left_end,
            right_start,
        }
    }

    pub fn hit_test(&self, px: f64, btn_w: usize) -> Option<CsdButton> {
        for &(btn, bx) in &self.buttons {
            if px >= bx as f64 && px < (bx + btn_w) as f64 {
                return Some(btn);
            }
        }
        None
    }
}

pub struct CsdStyle<'a> {
    pub titlebar_h: usize,
    pub border_w: usize,
    pub btn_w: usize,
    pub title_px: f32,
    pub layout: &'a CsdLayout,
    pub right_info: &'a str,
    pub bg: Rgb,
    pub fg: Rgb,
    pub activated: bool,
    pub maximized: bool,
    pub menu_open: bool,
    pub hovered: Option<CsdButton>,
    pub pressed: Option<CsdButton>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    ZoomDec,
    ZoomInc,
    FitPrev,
    FitNext,
    PagePrev,
    PageNext,
    ThemePrev,
    ThemeNext,
    Reload,
}

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64
            && px < (self.x + self.w) as f64
            && py >= self.y as f64
            && py < (self.y + self.h) as f64
    }
}

pub struct MenuLayout {
    pub panel: Rect,
    pub row_h: usize,
    pub pad: usize,
    pub font_px: f32,
    pub items: [(MenuAction, Rect); 9],
    pub row_ys: [usize; 5],
    pub value_x: usize,
    pub value_w: usize,
}

impl MenuLayout {
    pub fn compute(buf_w: usize, buf_h: usize, top_y: usize, scale: i32) -> Option<Self> {
        let s = |v: i32| ((v * scale + 60) / 120).max(1) as usize;
        let pad = s(10);
        let row_h = s(30);
        let gap = s(4);
        let panel_w = s(310).min(buf_w.saturating_sub(pad * 2));
        let panel_h = pad * 2 + row_h * 5 + gap * 4;
        if panel_w < s(180) || buf_h < top_y + s(80) {
            return None;
        }
        let panel_h = panel_h.min(buf_h.saturating_sub(top_y + pad));
        let x0 = s(8).min(buf_w.saturating_sub(panel_w));
        let y0 = (top_y + s(4)).min(buf_h.saturating_sub(panel_h));
        let panel = Rect {
            x: x0,
            y: y0,
            w: panel_w,
            h: panel_h,
        };

        let mut row_ys = [0usize; 5];
        for (i, ry) in row_ys.iter_mut().enumerate() {
            *ry = y0 + pad + i * (row_h + gap);
        }

        let ctrl_w = s(28);
        let ctrl_h = row_h.saturating_sub(s(4));
        let ctrl_y = |ry: usize| ry + (row_h.saturating_sub(ctrl_h)) / 2;

        let right_edge = x0 + panel_w - pad;
        let label_w = s(72);
        let right_ctrl_x = right_edge.saturating_sub(ctrl_w);
        let left_ctrl_x = (x0 + pad + label_w).min(right_ctrl_x.saturating_sub(ctrl_w + s(4)));
        let value_x = left_ctrl_x + ctrl_w + s(4);
        let value_w = right_ctrl_x.saturating_sub(value_x + s(4));

        let items = [
            (
                MenuAction::ZoomDec,
                Rect {
                    x: left_ctrl_x,
                    y: ctrl_y(row_ys[0]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::ZoomInc,
                Rect {
                    x: right_ctrl_x,
                    y: ctrl_y(row_ys[0]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::FitPrev,
                Rect {
                    x: left_ctrl_x,
                    y: ctrl_y(row_ys[1]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::FitNext,
                Rect {
                    x: right_ctrl_x,
                    y: ctrl_y(row_ys[1]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::PagePrev,
                Rect {
                    x: left_ctrl_x,
                    y: ctrl_y(row_ys[2]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::PageNext,
                Rect {
                    x: right_ctrl_x,
                    y: ctrl_y(row_ys[2]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::ThemePrev,
                Rect {
                    x: left_ctrl_x,
                    y: ctrl_y(row_ys[3]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::ThemeNext,
                Rect {
                    x: right_ctrl_x,
                    y: ctrl_y(row_ys[3]),
                    w: ctrl_w,
                    h: ctrl_h,
                },
            ),
            (
                MenuAction::Reload,
                Rect {
                    x: x0 + pad,
                    y: ctrl_y(row_ys[4]),
                    w: panel_w.saturating_sub(pad * 2),
                    h: ctrl_h,
                },
            ),
        ];

        Some(Self {
            panel,
            row_h,
            pad,
            font_px: ((14.0 * scale as f32) / 120.0).max(10.0),
            items,
            row_ys,
            value_x,
            value_w,
        })
    }

    pub fn hit_test(&self, px: f64, py: f64) -> Option<MenuAction> {
        for &(act, rect) in &self.items {
            if rect.contains(px, py) {
                return Some(act);
            }
        }
        None
    }
}

pub struct MenuView<'a> {
    pub zoom_pct: u32,
    pub fit_label: &'a str,
    pub page: usize,
    pub page_count: usize,
    pub invert: bool,
    pub reloaded: bool,
    pub bg: Rgb,
    pub fg: Rgb,
    pub hovered: Option<MenuAction>,
}

pub struct UiFont {
    font: Font,
    fallback: Font,
    ui_font: Option<Font>,
    px_size: f32,
    pub cwidth: usize,
    pub cheight: usize,
    ascent: i32,
    cache: HashMap<char, Vec<u8>>,
}

impl UiFont {
    pub fn new(height_px: i32) -> Self {
        let fallback = Font::from_bytes(FALLBACK_TTF, FontSettings::default())
            .expect("embedded fallback font");
        let font = resolve_font_file("monospace")
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| Font::from_bytes(b, FontSettings::default()).ok())
            .unwrap_or_else(|| {
                Font::from_bytes(FALLBACK_TTF, FontSettings::default())
                    .expect("embedded fallback font")
            });
        let mut f = Self {
            font,
            fallback,
            ui_font: None,
            px_size: 14.0,
            cwidth: 8,
            cheight: 14,
            ascent: 11,
            cache: HashMap::new(),
        };
        f.rescale(height_px);
        f
    }

    pub fn set_ui_font(&mut self, path: &str) {
        if let Ok(bytes) = fs::read(path)
            && let Ok(f) = Font::from_bytes(bytes, FontSettings::default())
        {
            self.ui_font = Some(f);
        }
    }

    fn ui_font(&self) -> &Font {
        self.ui_font.as_ref().unwrap_or(&self.font)
    }

    pub fn rescale(&mut self, height_px: i32) {
        let px = height_px.max(8) as f32;
        if (self.px_size - px).abs() < 0.25 {
            return;
        }
        self.px_size = px;
        let m = self.font.metrics('M', px);
        self.cwidth = m.advance_width.round().max(1.0) as usize;
        if let Some(lm) = self.font.horizontal_line_metrics(px) {
            self.cheight = (lm.ascent - lm.descent).ceil().max(1.0) as usize;
            self.ascent = lm.ascent.ceil() as i32;
        } else {
            self.cheight = px.ceil() as usize;
            self.ascent = (px * 0.8).ceil() as i32;
        }
        self.cache.clear();
    }

    fn glyph(&mut self, ch: char) -> &[u8] {
        if !self.cache.contains_key(&ch) {
            let cw = self.cwidth;
            let ch_h = self.cheight;
            let mut out = vec![0u8; cw * ch_h];
            let face = if self.font.lookup_glyph_index(ch) != 0 {
                &self.font
            } else {
                &self.fallback
            };
            let (m, bmp) = face.rasterize(ch, self.px_size);
            if m.width > 0 && m.height > 0 {
                let x0 = m.xmin;
                let y0 = self.ascent - m.height as i32 - m.ymin;
                for gy in 0..m.height {
                    let dy = y0 + gy as i32;
                    if dy < 0 || dy >= ch_h as i32 {
                        continue;
                    }
                    for gx in 0..m.width {
                        let dx = x0 + gx as i32;
                        if dx < 0 || dx >= cw as i32 {
                            continue;
                        }
                        out[dy as usize * cw + dx as usize] = bmp[gy * m.width + gx];
                    }
                }
            }
            self.cache.insert(ch, out);
        }
        &self.cache[&ch]
    }

    pub fn draw_text(
        &mut self,
        buf: &mut [u32],
        buf_w: usize,
        buf_h: usize,
        (mut x, y): (i32, i32),
        text: &str,
        fg: u32,
    ) {
        let fg_r = (fg >> 16) & 0xff;
        let fg_g = (fg >> 8) & 0xff;
        let fg_b = fg & 0xff;
        let cw = self.cwidth;
        let ch_h = self.cheight;

        for ch in text.chars() {
            if x >= buf_w as i32 {
                break;
            }
            if x + cw as i32 > 0 {
                let bmp = self.glyph(ch);
                for gy in 0..ch_h {
                    let py = y + gy as i32;
                    if py < 0 || py >= buf_h as i32 {
                        continue;
                    }
                    let row = py as usize * buf_w;
                    let grow = gy * cw;
                    for gx in 0..cw {
                        let px = x + gx as i32;
                        if px < 0 || px >= buf_w as i32 {
                            continue;
                        }
                        let a = bmp[grow + gx] as u32;
                        if a == 0 {
                            continue;
                        }
                        let idx = row + px as usize;
                        if a == 255 {
                            buf[idx] = fg;
                        } else {
                            let bg = buf[idx];
                            let bg_r = (bg >> 16) & 0xff;
                            let bg_g = (bg >> 8) & 0xff;
                            let bg_b = bg & 0xff;
                            let inv = 255 - a;
                            let r = (fg_r * a + bg_r * inv) / 255;
                            let g = (fg_g * a + bg_g * inv) / 255;
                            let b = (fg_b * a + bg_b * inv) / 255;
                            buf[idx] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
                        }
                    }
                }
            }
            x += cw as i32;
        }
    }
}

pub fn fill_rect(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    (x, y): (i32, i32),
    (w, h): (i32, i32),
    color: u32,
) {
    let x0 = x.max(0) as usize;
    let y0 = y.max(0) as usize;
    let x1 = (x + w).min(buf_w as i32).max(0) as usize;
    let y1 = (y + h).min(buf_h as i32).max(0) as usize;
    if x0 >= x1 {
        return;
    }
    for py in y0..y1 {
        let row = py * buf_w;
        buf[row + x0..row + x1].fill(color);
    }
}

pub fn blend_rect(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    (x, y): (i32, i32),
    (w, h): (i32, i32),
    color_rgb: u32,
    alpha: u8,
) {
    let a = alpha as u32;
    let inv = 255 - a;
    let sr = (color_rgb >> 16) & 0xff;
    let sg = (color_rgb >> 8) & 0xff;
    let sb = color_rgb & 0xff;

    let x0 = x.max(0) as usize;
    let y0 = y.max(0) as usize;
    let x1 = (x + w).min(buf_w as i32).max(0) as usize;
    let y1 = (y + h).min(buf_h as i32).max(0) as usize;
    for py in y0..y1 {
        let row = py * buf_w;
        for px in x0..x1 {
            let bg = buf[row + px];
            let br = (bg >> 16) & 0xff;
            let bg_g = (bg >> 8) & 0xff;
            let bb = bg & 0xff;
            let r = (sr * a + br * inv) / 255;
            let g = (sg * a + bg_g * inv) / 255;
            let b = (sb * a + bb * inv) / 255;
            buf[row + px] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
        }
    }
}

/// Blit an RGB24 `RenderedPage` into `buf` at destination rectangle `(dst_x, dst_y, dst_w, dst_h)`
/// clipped to `(clip_y0..clip_y1)`, with optional dark-mode inversion.
#[allow(clippy::too_many_arguments)]
pub fn blit_page(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    clip_y0: usize,
    clip_y1: usize,
    page: &RenderedPage,
    dst_x: i32,
    dst_y: i32,
    dst_w: usize,
    dst_h: usize,
    invert: bool,
) {
    if dst_w == 0 || dst_h == 0 || page.width == 0 || page.height == 0 {
        return;
    }

    let x0 = dst_x.max(0) as usize;
    let y0 = dst_y.max(clip_y0 as i32) as usize;
    let x1 = (dst_x + dst_w as i32).min(buf_w as i32).max(0) as usize;
    let y1 = (dst_y + dst_h as i32).min(clip_y1.min(buf_h) as i32).max(0) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let rgb = &page.rgb;
    let sw = page.width;
    let sh = page.height;
    let dark_lut = if invert {
        Some(build_dark_gray_lut())
    } else {
        None
    };

    if sw == dst_w && sh == dst_h {
        // Fast 1:1 copy path.
        for py in y0..y1 {
            let sy = (py as i32 - dst_y) as usize;
            let srow = sy * sw * 3;
            let drow = py * buf_w;
            for px in x0..x1 {
                let sx = (px as i32 - dst_x) as usize;
                let si = srow + sx * 3;
                let (r, g, b) = (rgb[si], rgb[si + 1], rgb[si + 2]);
                buf[drow + px] = if let Some(ref lut) = dark_lut {
                    recolor_dark_rgb(r, g, b, lut)
                } else {
                    0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
                };
            }
        }
    } else {
        // Bilinear scaling for crisp previews while higher-DPI render is in flight.
        let scale_x = (sw as f64) / (dst_w as f64);
        let scale_y = (sh as f64) / (dst_h as f64);
        let max_sx = sw - 1;
        let max_sy = sh - 1;

        for py in y0..y1 {
            let fy = ((py as i32 - dst_y) as f64 + 0.5) * scale_y - 0.5;
            let sy0 = fy.floor().clamp(0.0, max_sy as f64) as usize;
            let sy1 = (sy0 + 1).min(max_sy);
            let wy = (fy - sy0 as f64).clamp(0.0, 1.0);
            let wy0 = (1.0 - wy) as f32;
            let wy1 = wy as f32;
            let srow0 = sy0 * sw * 3;
            let srow1 = sy1 * sw * 3;
            let drow = py * buf_w;

            for px in x0..x1 {
                let fx = ((px as i32 - dst_x) as f64 + 0.5) * scale_x - 0.5;
                let sx0 = fx.floor().clamp(0.0, max_sx as f64) as usize;
                let sx1 = (sx0 + 1).min(max_sx);
                let wx = (fx - sx0 as f64).clamp(0.0, 1.0) as f32;
                let wx0 = 1.0 - wx;

                let i00 = srow0 + sx0 * 3;
                let i10 = srow0 + sx1 * 3;
                let i01 = srow1 + sx0 * 3;
                let i11 = srow1 + sx1 * 3;

                let w00 = wx0 * wy0;
                let w10 = wx * wy0;
                let w01 = wx0 * wy1;
                let w11 = wx * wy1;

                let r = (rgb[i00] as f32 * w00
                    + rgb[i10] as f32 * w10
                    + rgb[i01] as f32 * w01
                    + rgb[i11] as f32 * w11) as u8;
                let g = (rgb[i00 + 1] as f32 * w00
                    + rgb[i10 + 1] as f32 * w10
                    + rgb[i01 + 1] as f32 * w01
                    + rgb[i11 + 1] as f32 * w11) as u8;
                let b = (rgb[i00 + 2] as f32 * w00
                    + rgb[i10 + 2] as f32 * w10
                    + rgb[i01 + 2] as f32 * w01
                    + rgb[i11 + 2] as f32 * w11) as u8;

                buf[drow + px] = if let Some(ref lut) = dark_lut {
                    recolor_dark_rgb(r, g, b, lut)
                } else {
                    0xFF00_0000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
                };
            }
        }
    }
}

fn blend_pixel(dst: &mut u32, fg: u32, alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        *dst = fg;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let sr = (fg >> 16) & 0xff;
    let sg = (fg >> 8) & 0xff;
    let sb = fg & 0xff;
    let br = (*dst >> 16) & 0xff;
    let bg = (*dst >> 8) & 0xff;
    let bb = *dst & 0xff;
    let r = (sr * a + br * inv) / 255;
    let g = (sg * a + bg * inv) / 255;
    let b = (sb * a + bb * inv) / 255;
    *dst = 0xFF00_0000 | (r << 16) | (g << 8) | b;
}

fn fill_circle(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    cx: i32,
    cy: i32,
    radius: i32,
    color: u32,
) {
    if radius <= 0 {
        return;
    }
    let r = radius as f32;
    let y0 = (cy - radius - 1).max(0) as usize;
    let y1 = (cy + radius + 2).min(buf_h as i32).max(0) as usize;
    let x0 = (cx - radius - 1).max(0) as usize;
    let x1 = (cx + radius + 2).min(buf_w as i32).max(0) as usize;
    for py in y0..y1 {
        let dy = py as f32 - cy as f32;
        let row = py * buf_w;
        for px in x0..x1 {
            let dx = px as f32 - cx as f32;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(&mut buf[row + px], color, (cov * 255.0).round() as u8);
            }
        }
    }
}

fn draw_line(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    (x0, y0): (i32, i32),
    (x1, y1): (i32, i32),
    thickness: i32,
    color: u32,
) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    let half = thickness / 2;
    for i in 0..=steps {
        let cx = x0 + (x1 - x0) * i / steps;
        let cy = y0 + (y1 - y0) * i / steps;
        for dy in -half..=(thickness - 1 - half) {
            for dx in -half..=(thickness - 1 - half) {
                let px = cx + dx;
                let py = cy + dy;
                if px >= 0 && py >= 0 && (px as usize) < buf_w && (py as usize) < buf_h {
                    buf[py as usize * buf_w + px as usize] = color;
                }
            }
        }
    }
}

fn round_top_corners(buf: &mut [u32], width: usize, height: usize, bw: usize, border: u32) {
    let radius = (height / 3).min(width / 2);
    let center = radius as f32 - 0.5;
    for y in 0..radius {
        for x in 0..radius {
            let dx = center - x as f32;
            let dy = center - y as f32;
            let depth = radius as f32 + 0.5 - (dx * dx + dy * dy).sqrt();
            if depth >= bw as f32 + 1.0 {
                break;
            }
            // Keep the curved border and its antialiased edge premultiplied for Wayland.
            let inside = (depth - bw as f32).clamp(0.0, 1.0);
            let rim = depth.clamp(0.0, 1.0) - inside;
            for col in [x, width - 1 - x] {
                let pixel = &mut buf[y * width + col];
                let bg = pixel.to_le_bytes();
                let edge = border.to_le_bytes();
                *pixel = u32::from_le_bytes(std::array::from_fn(|i| {
                    (bg[i] as f32 * inside + edge[i] as f32 * rim).round() as u8
                }));
            }
        }
    }
}

pub fn draw_csd(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    fonts: &UiFont,
    title: &str,
    style: &CsdStyle<'_>,
) {
    let th = style.titlebar_h.min(buf_h);
    let bw = style.border_w;
    let light = is_light(style.bg);

    let bar_rgb = if style.activated {
        shift_rgb(style.bg, if light { -16 } else { 18 })
    } else {
        shift_rgb(style.bg, if light { -8 } else { 10 })
    };
    let border_rgb = shift_rgb(style.bg, if light { -48 } else { 42 });
    let divider_rgb = shift_rgb(bar_rgb, if light { -22 } else { 20 });
    let icon_rgb = if style.activated {
        style.fg
    } else {
        blend_rgb_50(style.fg, bar_rgb)
    };
    let rest_pill_rgb = shift_rgb(bar_rgb, if light { -10 } else { 12 });
    let hover_rgb = shift_rgb(bar_rgb, if light { -18 } else { 22 });
    let press_rgb = shift_rgb(bar_rgb, if light { -30 } else { 34 });
    let close_hover_rgb = Rgb(210, 56, 56);
    let close_press_rgb = Rgb(175, 40, 40);

    let bar_bg = rgb_u32(bar_rgb);
    let border_col = rgb_u32(border_rgb);
    let divider_col = rgb_u32(divider_rgb);
    let icon_col = rgb_u32(icon_rgb);
    let rest_pill = rgb_u32(rest_pill_rgb);
    let hover_pill = rgb_u32(hover_rgb);
    let press_pill = rgb_u32(press_rgb);
    let close_hover = rgb_u32(close_hover_rgb);
    let close_press = rgb_u32(close_press_rgb);

    fill_rect(buf, buf_w, buf_h, (0, 0), (buf_w as i32, th as i32), bar_bg);
    if th >= 2 {
        let div_h = bw.max(1);
        fill_rect(
            buf,
            buf_w,
            buf_h,
            (0, (th - div_h) as i32),
            (buf_w as i32, div_h as i32),
            divider_col,
        );
    }

    let btn_w = style.btn_w;
    let stroke = ((th + 14) / 30).max(1) as i32;
    let half_ic = (th / 9).max(3) as i32;
    let pill_r = (th.min(btn_w) / 3) as i32;

    for &(btn, bx) in &style.layout.buttons {
        if bx >= buf_w {
            continue;
        }
        let is_pressed = style.pressed == Some(btn) || (btn == CsdButton::Menu && style.menu_open);
        let is_hovered = style.hovered == Some(btn);
        let mut fg = icon_col;
        let cx = (bx + btn_w / 2) as i32;
        let cy = (th / 2) as i32;

        if btn == CsdButton::Close && (is_pressed || is_hovered) {
            let bg = if is_pressed { close_press } else { close_hover };
            fill_circle(buf, buf_w, buf_h, cx, cy, pill_r, bg);
            fg = 0xFFFFFFFF;
        } else if is_pressed || is_hovered {
            let bg = if is_pressed { press_pill } else { hover_pill };
            fill_circle(buf, buf_w, buf_h, cx, cy, pill_r, bg);
        } else if btn != CsdButton::Menu {
            fill_circle(buf, buf_w, buf_h, cx, cy, pill_r, rest_pill);
        }

        match btn {
            CsdButton::Menu => {
                let half_width = (th / 6) as i32;
                for y in [cy - half_ic, cy, cy + half_ic] {
                    draw_line(
                        buf,
                        buf_w,
                        buf_h,
                        (cx - half_width, y),
                        (cx + half_width, y),
                        stroke,
                        fg,
                    );
                }
            }
            CsdButton::Minimize => {
                draw_line(
                    buf,
                    buf_w,
                    buf_h,
                    (cx - half_ic, cy + half_ic / 2),
                    (cx + half_ic, cy + half_ic / 2),
                    stroke,
                    fg,
                );
            }
            CsdButton::Maximize => {
                if style.maximized {
                    let s = (half_ic * 3) / 4;
                    let off = (stroke + 1).max(2);
                    let fx0 = cx - s;
                    let fy0 = cy - s + off / 2;
                    let fx1 = cx + s - off / 2;
                    let fy1 = cy + s;
                    draw_line(buf, buf_w, buf_h, (fx0, fy0), (fx1, fy0), stroke, fg);
                    draw_line(buf, buf_w, buf_h, (fx0, fy1), (fx1, fy1), stroke, fg);
                    draw_line(buf, buf_w, buf_h, (fx0, fy0), (fx0, fy1), stroke, fg);
                    draw_line(buf, buf_w, buf_h, (fx1, fy0), (fx1, fy1), stroke, fg);
                    let bx0 = fx0 + off;
                    let by0 = fy0 - off;
                    let bx1 = fx1 + off;
                    let by1 = fy1 - off;
                    draw_line(buf, buf_w, buf_h, (bx0, by0), (bx1, by0), stroke, fg);
                    draw_line(buf, buf_w, buf_h, (bx1, by0), (bx1, by1), stroke, fg);
                } else {
                    draw_line(
                        buf,
                        buf_w,
                        buf_h,
                        (cx - half_ic, cy - half_ic),
                        (cx + half_ic, cy - half_ic),
                        stroke,
                        fg,
                    );
                    draw_line(
                        buf,
                        buf_w,
                        buf_h,
                        (cx - half_ic, cy + half_ic),
                        (cx + half_ic, cy + half_ic),
                        stroke,
                        fg,
                    );
                    draw_line(
                        buf,
                        buf_w,
                        buf_h,
                        (cx - half_ic, cy - half_ic),
                        (cx - half_ic, cy + half_ic),
                        stroke,
                        fg,
                    );
                    draw_line(
                        buf,
                        buf_w,
                        buf_h,
                        (cx + half_ic, cy - half_ic),
                        (cx + half_ic, cy + half_ic),
                        stroke,
                        fg,
                    );
                }
            }
            CsdButton::Close => {
                draw_line(
                    buf,
                    buf_w,
                    buf_h,
                    (cx - half_ic, cy - half_ic),
                    (cx + half_ic, cy + half_ic),
                    stroke,
                    fg,
                );
                draw_line(
                    buf,
                    buf_w,
                    buf_h,
                    (cx + half_ic, cy - half_ic),
                    (cx - half_ic, cy + half_ic),
                    stroke,
                    fg,
                );
            }
        }
    }

    // Right-aligned info text (just left of right-side window buttons) + centered title text.
    let gap = (th / 4).max(6);
    let text_margin = style.layout.left_end + gap;
    let mut avail_right = style.layout.right_start.saturating_sub(gap);
    let title_px = style.title_px.clamp(10.0, (th as f32 * 0.52).max(10.0));

    if !style.right_info.is_empty() && avail_right > text_margin + gap * 2 {
        let info_px = (title_px * 0.85).max(10.0);
        let ui_font = fonts.ui_font();
        let glyphs: Vec<_> = style
            .right_info
            .chars()
            .map(|ch| {
                let f = if ui_font.lookup_glyph_index(ch) != 0 {
                    ui_font
                } else if fonts.font.lookup_glyph_index(ch) != 0 {
                    &fonts.font
                } else {
                    &fonts.fallback
                };
                f.rasterize(ch, info_px)
            })
            .collect();
        let info_w: f32 = glyphs.iter().map(|(m, _)| m.advance_width).sum();
        let max_info_w = ((avail_right - text_margin) as f32) * 0.65;
        if info_w <= max_info_w {
            let info_x0 = (avail_right as f32 - info_w)
                .floor()
                .max(text_margin as f32) as usize;
            let info_col = rgb_u32(blend_rgb_50(icon_rgb, bar_rgb));
            let baseline = if let Some(lm) = ui_font.horizontal_line_metrics(info_px) {
                (th as f32 + lm.ascent + lm.descent) / 2.0
            } else {
                (th as f32 + info_px * 0.7) / 2.0
            };
            let mut pen_x = info_x0 as f32;
            for (m, bmp) in glyphs {
                let gx0 = pen_x.round() as i32 + m.xmin;
                let gy0 = baseline.round() as i32 - m.height as i32 - m.ymin;
                for gy in 0..m.height {
                    let py = gy0 + gy as i32;
                    if py < 0 || py as usize >= th {
                        continue;
                    }
                    for gx in 0..m.width {
                        let px = gx0 + gx as i32;
                        if px < info_x0 as i32 || px as usize >= avail_right {
                            continue;
                        }
                        let a = bmp[gy * m.width + gx];
                        blend_pixel(&mut buf[py as usize * buf_w + px as usize], info_col, a);
                    }
                }
                pen_x += m.advance_width;
            }
            avail_right = info_x0.saturating_sub(gap);
        }
    }

    if !title.is_empty() && avail_right > text_margin {
        let ui_font = fonts.ui_font();
        let glyphs: Vec<_> = title
            .chars()
            .map(|ch| {
                let f = if ui_font.lookup_glyph_index(ch) != 0 {
                    ui_font
                } else if fonts.font.lookup_glyph_index(ch) != 0 {
                    &fonts.font
                } else {
                    &fonts.fallback
                };
                f.rasterize(ch, title_px)
            })
            .collect();
        let total_w: f32 = glyphs.iter().map(|(m, _)| m.advance_width).sum();
        let max_w = (avail_right - text_margin) as f32;
        let mut pen_x = if total_w <= max_w {
            ((buf_w as f32 - total_w) / 2.0).clamp(text_margin as f32, avail_right as f32 - total_w)
        } else {
            text_margin as f32
        };
        let baseline = if let Some(lm) = ui_font.horizontal_line_metrics(title_px) {
            (th as f32 + lm.ascent + lm.descent) / 2.0
        } else {
            (th as f32 + title_px * 0.7) / 2.0
        };

        for (m, bmp) in glyphs {
            if pen_x + m.advance_width > avail_right as f32 {
                break;
            }
            let gx0 = pen_x.round() as i32 + m.xmin;
            let gy0 = baseline.round() as i32 - m.height as i32 - m.ymin;
            for gy in 0..m.height {
                let py = gy0 + gy as i32;
                if py < 0 || py as usize >= th {
                    continue;
                }
                for gx in 0..m.width {
                    let px = gx0 + gx as i32;
                    if px < text_margin as i32 || px as usize >= avail_right {
                        continue;
                    }
                    let a = bmp[gy * m.width + gx];
                    blend_pixel(&mut buf[py as usize * buf_w + px as usize], icon_col, a);
                }
            }
            pen_x += m.advance_width;
        }
    }

    if bw > 0 {
        let bw_i = bw as i32;
        fill_rect(buf, buf_w, buf_h, (0, 0), (buf_w as i32, bw_i), border_col);
        fill_rect(
            buf,
            buf_w,
            buf_h,
            (0, buf_h.saturating_sub(bw) as i32),
            (buf_w as i32, bw_i),
            border_col,
        );
        fill_rect(buf, buf_w, buf_h, (0, 0), (bw_i, buf_h as i32), border_col);
        fill_rect(
            buf,
            buf_w,
            buf_h,
            (buf_w.saturating_sub(bw) as i32, 0),
            (bw_i, buf_h as i32),
            border_col,
        );
        round_top_corners(buf, buf_w, th, bw, border_col);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_ui_text(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    fonts: &UiFont,
    text: &str,
    px_size: f32,
    rect: Rect,
    center: bool,
    color: Rgb,
) {
    if text.is_empty() || rect.w == 0 || rect.h == 0 {
        return;
    }
    let ui_font = fonts.ui_font();
    let glyphs: Vec<_> = text
        .chars()
        .map(|ch| {
            let f = if ui_font.lookup_glyph_index(ch) != 0 {
                ui_font
            } else if fonts.font.lookup_glyph_index(ch) != 0 {
                &fonts.font
            } else {
                &fonts.fallback
            };
            f.rasterize(ch, px_size)
        })
        .collect();
    let total_w: f32 = glyphs.iter().map(|(m, _)| m.advance_width).sum();
    let mut pen_x = if center && total_w < rect.w as f32 {
        rect.x as f32 + (rect.w as f32 - total_w) / 2.0
    } else {
        rect.x as f32
    };
    let baseline = if let Some(lm) = ui_font.horizontal_line_metrics(px_size) {
        rect.y as f32 + (rect.h as f32 + lm.ascent + lm.descent) / 2.0
    } else {
        rect.y as f32 + (rect.h as f32 + px_size * 0.7) / 2.0
    };
    let max_x = (rect.x + rect.w).min(buf_w);
    let max_y = (rect.y + rect.h).min(buf_h);
    let col_px = rgb_u32(color);

    for (m, bmp) in glyphs {
        if pen_x + m.advance_width > max_x as f32 {
            break;
        }
        let gx0 = pen_x.round() as i32 + m.xmin;
        let gy0 = baseline.round() as i32 - m.height as i32 - m.ymin;
        for gy in 0..m.height {
            let py = gy0 + gy as i32;
            if py < rect.y as i32 || py as usize >= max_y {
                continue;
            }
            for gx in 0..m.width {
                let px = gx0 + gx as i32;
                if px < rect.x as i32 || px as usize >= max_x {
                    continue;
                }
                let a = bmp[gy * m.width + gx];
                blend_pixel(&mut buf[py as usize * buf_w + px as usize], col_px, a);
            }
        }
        pen_x += m.advance_width;
    }
}

pub fn draw_menu(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    fonts: &UiFont,
    layout: &MenuLayout,
    view: &MenuView<'_>,
) {
    let light = is_light(view.bg);
    let panel_rgb = shift_rgb(view.bg, if light { -12 } else { 22 });
    let border_rgb = shift_rgb(view.bg, if light { -60 } else { 58 });
    let btn_rgb = shift_rgb(panel_rgb, if light { -16 } else { 18 });
    let btn_hover_rgb = shift_rgb(panel_rgb, if light { -30 } else { 36 });
    let reload_rgb = if view.reloaded {
        Rgb(46, 138, 76)
    } else if light {
        Rgb(38, 102, 184)
    } else {
        Rgb(54, 114, 196)
    };
    let reload_hover_rgb = shift_rgb(reload_rgb, 18);

    let panel_px = rgb_u32(panel_rgb);
    let border_px = rgb_u32(border_rgb);
    let p = layout.panel;

    fill_rect(
        buf,
        buf_w,
        buf_h,
        (p.x as i32, p.y as i32),
        (p.w as i32, p.h as i32),
        panel_px,
    );
    fill_rect(
        buf,
        buf_w,
        buf_h,
        (p.x as i32, p.y as i32),
        (p.w as i32, 1),
        border_px,
    );
    fill_rect(
        buf,
        buf_w,
        buf_h,
        (p.x as i32, (p.y + p.h.saturating_sub(1)) as i32),
        (p.w as i32, 1),
        border_px,
    );
    fill_rect(
        buf,
        buf_w,
        buf_h,
        (p.x as i32, p.y as i32),
        (1, p.h as i32),
        border_px,
    );
    fill_rect(
        buf,
        buf_w,
        buf_h,
        ((p.x + p.w.saturating_sub(1)) as i32, p.y as i32),
        (1, p.h as i32),
        border_px,
    );

    let labels = ["Zoom", "Fit", "Page", "Theme"];
    for (i, label) in labels.iter().enumerate() {
        let r = Rect {
            x: p.x + layout.pad,
            y: layout.row_ys[i],
            w: layout.value_x.saturating_sub(p.x + layout.pad),
            h: layout.row_h,
        };
        draw_ui_text(
            buf,
            buf_w,
            buf_h,
            fonts,
            label,
            layout.font_px,
            r,
            false,
            view.fg,
        );
    }

    let zoom_txt = format!("{}%", view.zoom_pct);
    let page_txt = format!("{} / {}", view.page, view.page_count);
    let theme_txt = if view.invert { "Dark" } else { "Light" };
    let values = [
        (0usize, zoom_txt.as_str()),
        (1, view.fit_label),
        (2, page_txt.as_str()),
        (3, theme_txt),
    ];
    for (row_idx, val) in values {
        let r = Rect {
            x: layout.value_x,
            y: layout.row_ys[row_idx],
            w: layout.value_w,
            h: layout.row_h,
        };
        draw_ui_text(
            buf,
            buf_w,
            buf_h,
            fonts,
            val,
            layout.font_px,
            r,
            true,
            view.fg,
        );
    }

    let reload_label = if view.reloaded {
        "Reloaded!"
    } else {
        "Reload PDF"
    };

    for &(act, rect) in &layout.items {
        let hovered = view.hovered == Some(act);
        let (bg_c, fg_c, text) = match act {
            MenuAction::ZoomDec => (if hovered { btn_hover_rgb } else { btn_rgb }, view.fg, "-"),
            MenuAction::ZoomInc => (if hovered { btn_hover_rgb } else { btn_rgb }, view.fg, "+"),
            MenuAction::FitPrev | MenuAction::PagePrev | MenuAction::ThemePrev => {
                (if hovered { btn_hover_rgb } else { btn_rgb }, view.fg, "<")
            }
            MenuAction::FitNext | MenuAction::PageNext | MenuAction::ThemeNext => {
                (if hovered { btn_hover_rgb } else { btn_rgb }, view.fg, ">")
            }
            MenuAction::Reload => (
                if hovered {
                    reload_hover_rgb
                } else {
                    reload_rgb
                },
                Rgb(255, 255, 255),
                reload_label,
            ),
        };
        let bg_px = rgb_u32(bg_c);
        fill_rect(
            buf,
            buf_w,
            buf_h,
            (rect.x as i32, rect.y as i32),
            (rect.w as i32, rect.h as i32),
            bg_px,
        );
        draw_ui_text(
            buf,
            buf_w,
            buf_h,
            fonts,
            text,
            layout.font_px,
            rect,
            true,
            fg_c,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_corners_preserve_premultiplied_alpha_and_content() {
        let mut pixels = [u32::MAX; 24 * 13];
        round_top_corners(&mut pixels, 24, 12, 1, u32::MAX);
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[1], pixels[22]);
        let alpha = pixels[1] >> 24;
        assert!((1..255).contains(&alpha));
        assert_eq!(pixels[1], alpha * 0x01010101);
        assert_eq!(pixels[12], u32::MAX);
        assert_eq!(pixels[12 * 24], u32::MAX);
    }

    #[test]
    fn parses_pango_font_descriptions() {
        assert_eq!(
            parse_pango_font("'Adwaita Sans Bold 11'"),
            ("Adwaita Sans:weight=bold".into(), Some(11.0))
        );
        assert_eq!(
            parse_pango_font("Noto Sans  10"),
            ("Noto Sans".into(), Some(10.0))
        );
    }

    #[test]
    fn parses_gnome_button_layout() {
        assert_eq!(
            parse_button_layout("icon:minimize,maximize,close"),
            (
                vec![],
                vec![
                    WindowButton::Minimize,
                    WindowButton::Maximize,
                    WindowButton::Close,
                ]
            )
        );
        assert_eq!(
            parse_button_layout("close,minimize,maximize:"),
            (
                vec![
                    WindowButton::Close,
                    WindowButton::Minimize,
                    WindowButton::Maximize,
                ],
                vec![]
            )
        );
    }

    #[test]
    fn recolor_dark_preserves_readability_and_hue() {
        let lut = build_dark_gray_lut();
        assert_eq!(recolor_dark_rgb(255, 255, 255, &lut), PAGE_BG_DARK);
        assert_eq!(recolor_dark_rgb(0, 0, 0, &lut), 0xFFDC_DFE4);

        // Dark blue link stays blue and bright on dark background.
        let blue = recolor_dark_rgb(0, 0, 176, &lut);
        let (br, bg, bb) = ((blue >> 16) & 0xFF, (blue >> 8) & 0xFF, blue & 0xFF);
        assert!(bb > br + 80 && bb > bg + 80 && bb > 200);

        // Near-white off-gray stays neutral dark without chroma blowup.
        let near_white = recolor_dark_rgb(254, 255, 255, &lut);
        let (nr, ng, nb) = (
            (near_white >> 16) & 0xFF,
            (near_white >> 8) & 0xFF,
            near_white & 0xFF,
        );
        assert!(nr < 40 && ng < 40 && nb < 40);
        assert!(nb.abs_diff(nr) < 5);
    }

    #[test]
    fn clips_rectangles_outside_the_right_edge() {
        let mut pixels = [0; 6];
        fill_rect(&mut pixels, 3, 2, (4, 0), (2, 2), 1);
        assert_eq!(pixels, [0; 6]);
        fill_rect(&mut pixels, 3, 2, (2, 0), (2, 2), 1);
        assert_eq!(pixels, [0, 0, 1, 0, 0, 1]);
    }
}
