use std::io::Write;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
    wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_manager_v1, zwp_primary_selection_device_v1,
    zwp_primary_selection_offer_v1, zwp_primary_selection_source_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::ipc::{IpcCommand, IpcServer, send_to_vmacs};
use crate::pdf::{LinkTarget, PdfDoc, SearchMatch, join_selected_words};
use crate::render::{
    CsdButton, CsdLayout, CsdStyle, DesktopUi, MenuAction, MenuLayout, MenuView, PAGE_BG_DARK,
    PAGE_BG_LIGHT, ShmMemory, Theme, UiFont, blend_rect, blit_page, detect_color_scheme,
    detect_desktop_ui, draw_csd, draw_menu, fill_rect, theme_for_scheme,
};
use crate::synctex::{ForwardResult, SyncTex};
use crate::xkb::{KEY_NO_SYMBOL, Keysym, MOD_ALT, MOD_CTRL, MOD_SHIFT, Xkb, keys, keysym_to_char};

const CSD_RESIZE_GRAB: i32 = 6;
const DOUBLE_CLICK_MS: u128 = 400;
const STATUS_BAR_H: i32 = 24;
const HIGHLIGHT_MS: u128 = 1800;
const RESIZE_DEBOUNCE_MS: u128 = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorShape {
    Default,
    Text,
    Pointer,
    Grabbing,
    ResizeN,
    ResizeS,
    ResizeE,
    ResizeW,
    ResizeNW,
    ResizeNE,
    ResizeSW,
    ResizeSE,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextSelection {
    page: usize,
    anchor: usize,
    focus: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HitZone {
    Client,
    Titlebar,
    Button(CsdButton),
    Resize(xdg_toplevel::ResizeEdge),
}

#[derive(Clone, Copy)]
struct PageBox {
    page: usize, // 1-based
    top_y: i32,  // physical px from top of virtual document
    w: usize,
    h: usize,
    dpi: u32,
}

fn scroll_thumb(view: usize, total: usize, offset: f64, scale: f64) -> Option<(i32, i32)> {
    if total <= view || view == 0 {
        return None;
    }
    let height = (view as f64 * view as f64 / total as f64)
        .max(24.0 * scale)
        .min(view as f64)
        .round();
    let progress = (offset * scale / (total - view) as f64).clamp(0.0, 1.0);
    Some((
        ((view as f64 - height) * progress).round() as i32,
        height as i32,
    ))
}

struct Scrollbar {
    top: i32,
    height: i32,
    travel: f64,
    max_scroll: f64,
}

impl Scrollbar {
    fn grab(&self, y: f64) -> f64 {
        let fraction = (y - self.top as f64) / self.height as f64;
        if (0.0..=1.0).contains(&fraction) {
            fraction
        } else {
            0.5
        }
    }

    fn target(&self, y: f64, grab: f64) -> f64 {
        ((y - grab * self.height as f64) / self.travel).clamp(0.0, 1.0) * self.max_scroll
    }
}

const SCROLL_HOLD_MS: u128 = 750;
const SCROLL_END_MS: u128 = 1000;

struct RepeatState {
    delay_ms: i32,
    interval_ms: i32,
    timeout_ms: i32,
    last_tick: Instant,
    key: u32,
    sym: Keysym,
    ch: Option<char>,
}

impl Default for RepeatState {
    fn default() -> Self {
        Self {
            delay_ms: -1,
            interval_ms: -1,
            timeout_ms: -1,
            last_tick: Instant::now(),
            key: 0,
            sym: KEY_NO_SYMBOL,
            ch: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    Width,
    Page,
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptMode {
    None,
    Search,
    GotoPage,
}

struct BufferSlot {
    wl_buf: Option<wl_buffer::WlBuffer>,
    mem: Option<ShmMemory>,
    width: usize,
    height: usize,
    busy: bool,
}

impl BufferSlot {
    fn empty() -> Self {
        Self {
            wl_buf: None,
            mem: None,
            width: 0,
            height: 0,
            busy: false,
        }
    }

    fn reset(&mut self) {
        if let Some(b) = self.wl_buf.take() {
            b.destroy();
        }
        self.mem = None;
        self.width = 0;
        self.height = 0;
    }
}

struct SyncHighlight {
    rect: ForwardResult,
    started: Instant,
}

pub struct ViewerConfig {
    pub pdf_path: PathBuf,
    pub initial_sync: Option<(PathBuf, usize)>,
    pub vmacs_sock: Option<PathBuf>,
    pub synctex_editor: Option<String>,
    pub invert: bool,
}

pub struct App {
    doc: PdfDoc,
    synctex: Option<SyncTex>,
    ipc: Option<IpcServer>,
    vmacs_sock: Option<PathBuf>,
    synctex_editor: Option<String>,

    // View state
    page: usize, // 1-based
    fit_mode: FitMode,
    zoom: f64, // multiplier on 72pt -> logical px (1.0 = 96dpi logical)
    scroll_x: f64,
    scroll_y: f64,
    last_scroll: Option<Instant>,
    scroll_hover: bool,
    scroll_grab: Option<f64>,
    invert: bool,

    // Search & prompt
    prompt: PromptMode,
    prompt_buf: String,
    search_query: String,
    search_matches: Vec<SearchMatch>,
    search_idx: usize,

    // Status message & SyncTeX highlight
    status_msg: Option<(String, Instant)>,
    highlight: Option<SyncHighlight>,

    // Wayland globals & objects
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional_scale_mgr: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    decoration_mgr: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    surface: Option<wl_surface::WlSurface>,
    viewport: Option<wp_viewport::WpViewport>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    xdg_toplevel: Option<xdg_toplevel::XdgToplevel>,
    decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    cursor_shape_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
    cursor_shape_dev: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    current_cursor: Option<CursorShape>,
    data_device_mgr: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    data_source: Option<wl_data_source::WlDataSource>,
    copy_data: String,
    ps_device_mgr:
        Option<zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1>,
    ps_device: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    ps_source: Option<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1>,
    ps_copy_data: String,

    // Window geometry & scale
    logical_w: i32,
    logical_h: i32,
    pending_w: i32,
    pending_h: i32,
    bounds_w: i32,
    bounds_h: i32,
    scale_120: u32, // fractional scale in 1/120ths (120 = 1.0x, 240 = 2.0x)
    use_csd: bool,
    maximized: bool,
    fullscreen: bool,
    activated: bool,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    closed: bool,
    resize_settled_at: Option<Instant>,
    buffers: [BufferSlot; 2],
    font: UiFont,
    ui: DesktopUi,
    theme: Theme,
    hovered_btn: Option<CsdButton>,
    pressed_btn: Option<CsdButton>,
    menu_open: bool,
    menu_hovered: Option<MenuAction>,
    menu_reloaded: bool,

    // Input state
    xkb: Xkb,
    repeat: RepeatState,
    pointer_x: f64,
    pointer_y: f64,
    pointer_serial: u32,
    last_input_serial: u32,
    axis_source: Option<wl_pointer::AxisSource>,
    pending_axis_x: f64,
    pending_axis_y: f64,
    last_titlebar_click: Option<Instant>,
    last_text_click: Option<(Instant, usize, usize)>,
    selection: Option<TextSelection>,
    sel_anchor: Option<(usize, usize)>,
    selecting: bool,
    sel_dragged: bool,
    dragging: bool,
    drag_last_x: f64,
    drag_last_y: f64,
    hovered_link: Option<LinkTarget>,
    pressed_link: Option<(LinkTarget, f64, f64)>,
    jump_back: Vec<(usize, f64)>,
    jump_forward: Vec<(usize, f64)>,
}

fn launch(command: &mut Command) -> std::io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn link_enabled(link: &LinkTarget, mods: u8) -> bool {
    match link {
        LinkTarget::Uri(_) | LinkTarget::RemoteFile { .. } => mods == MOD_CTRL,
        LinkTarget::GotoPage { .. } | LinkTarget::NamedAction(_) => mods == 0,
    }
}

impl App {
    fn new(cfg: ViewerConfig) -> Result<Self, String> {
        let doc = PdfDoc::open(cfg.pdf_path.clone())?;
        let synctex = SyncTex::load_for_pdf(&cfg.pdf_path);
        let ipc = IpcServer::bind_for_pdf(&cfg.pdf_path).ok();

        let ui = detect_desktop_ui();
        let theme = theme_for_scheme(detect_color_scheme());
        let mut font = UiFont::new(14);
        if let Some(ui_path) = &ui.ui_font_path {
            font.set_ui_font(ui_path);
        }

        let first_sz = doc.page_size(1);
        let (default_w, default_h) = if first_sz.width_pt > first_sz.height_pt {
            (1400, 960)
        } else {
            (1100, 1280)
        };

        let mut app = Self {
            doc,
            synctex,
            ipc,
            vmacs_sock: cfg.vmacs_sock,
            synctex_editor: cfg.synctex_editor,
            page: 1,
            fit_mode: FitMode::Width,
            zoom: 1.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            last_scroll: None,
            scroll_hover: false,
            scroll_grab: None,
            invert: cfg.invert,
            prompt: PromptMode::None,
            prompt_buf: String::new(),
            search_query: String::new(),
            search_matches: Vec::new(),
            search_idx: 0,
            status_msg: None,
            highlight: None,
            compositor: None,
            shm: None,
            wm_base: None,
            viewporter: None,
            fractional_scale_mgr: None,
            decoration_mgr: None,
            seat: None,
            keyboard: None,
            pointer: None,
            surface: None,
            viewport: None,
            xdg_surface: None,
            xdg_toplevel: None,
            decoration: None,
            cursor_shape_mgr: None,
            cursor_shape_dev: None,
            current_cursor: None,
            data_device_mgr: None,
            data_device: None,
            data_source: None,
            copy_data: String::new(),
            ps_device_mgr: None,
            ps_device: None,
            ps_source: None,
            ps_copy_data: String::new(),
            logical_w: default_w,
            logical_h: default_h,
            pending_w: 0,
            pending_h: 0,
            bounds_w: 0,
            bounds_h: 0,
            scale_120: 120,
            use_csd: false,
            maximized: false,
            fullscreen: false,
            activated: true,
            configured: false,
            dirty: true,
            frame_pending: false,
            closed: false,
            resize_settled_at: None,
            buffers: [BufferSlot::empty(), BufferSlot::empty()],
            font,
            ui,
            theme,
            hovered_btn: None,
            pressed_btn: None,
            menu_open: false,
            menu_hovered: None,
            menu_reloaded: false,
            xkb: Xkb::new().map_err(|e| e.to_string())?,
            repeat: RepeatState::default(),
            pointer_x: 0.0,
            pointer_y: 0.0,
            pointer_serial: 0,
            last_input_serial: 0,
            axis_source: None,
            pending_axis_x: 0.0,
            pending_axis_y: 0.0,
            last_titlebar_click: None,
            last_text_click: None,
            selection: None,
            sel_anchor: None,
            selecting: false,
            sel_dragged: false,
            dragging: false,
            drag_last_x: 0.0,
            drag_last_y: 0.0,
            hovered_link: None,
            pressed_link: None,
            jump_back: Vec::new(),
            jump_forward: Vec::new(),
        };

        if let Some((file, line)) = cfg.initial_sync {
            app.apply_forward_sync(&file, line);
        }

        Ok(app)
    }

    fn scale_f(&self) -> f64 {
        (self.scale_120 as f64) / 120.0
    }

    fn scale_px(&self, logical: i32) -> i32 {
        (logical * self.scale_120 as i32 + 60) / 120
    }

    fn phys_w(&self) -> usize {
        self.scale_px(self.logical_w.max(64)).max(64) as usize
    }

    fn phys_h(&self) -> usize {
        self.scale_px(self.logical_h.max(64)).max(64) as usize
    }

    fn csd_active(&self) -> bool {
        self.use_csd && !self.fullscreen
    }

    fn csd_h_logical(&self) -> i32 {
        if self.csd_active() {
            (self.ui.titlebar_font_px * 2.4).round().clamp(36.0, 48.0) as i32
        } else {
            0
        }
    }

    fn csd_h_phys(&self) -> usize {
        if self.csd_active() {
            self.scale_px(self.csd_h_logical()).max(24) as usize
        } else {
            0
        }
    }

    fn csd_border_phys(&self) -> usize {
        if self.csd_active() && !self.maximized {
            self.scale_px(1).max(1) as usize
        } else {
            0
        }
    }

    fn csd_layout(&self) -> CsdLayout {
        let btn_w = self.csd_h_phys();
        CsdLayout::compute(
            self.phys_w(),
            self.csd_border_phys(),
            btn_w,
            &self.ui.buttons_left,
            &self.ui.buttons_right,
        )
    }

    // Keep the scrollbar just inside the window resize handle.
    fn scroll_right(&self) -> i32 {
        self.phys_w() as i32
            - if self.csd_active() && !self.maximized {
                self.scale_px(CSD_RESIZE_GRAB).max(4)
            } else {
                0
            }
    }

    fn scrollbar(&self, total: usize) -> Option<Scrollbar> {
        let (_, _, _, view) = self.viewport_rect_phys();
        let scale = self.scale_f();
        let (top, height) = scroll_thumb(view, total, self.scroll_y, scale)?;
        let travel = view as f64 - height as f64;
        (travel > 0.0).then_some(Scrollbar {
            top,
            height,
            travel,
            max_scroll: (total - view) as f64 / scale,
        })
    }

    fn scroll_pointer_y(&self) -> f64 {
        self.pointer_y * self.scale_f() - self.csd_h_phys() as f64
    }

    fn update_scroll_hover(&mut self) -> Option<Scrollbar> {
        let x = self.pointer_x * self.scale_f();
        let right = self.scroll_right();
        let y = self.scroll_pointer_y();
        let bar = if x >= (right - self.scale_px(14)) as f64
            && x < right as f64
            && y >= 0.0
            && y < self.viewport_rect_phys().3 as f64
            && self.hit_test(self.pointer_x, self.pointer_y) == HitZone::Client
            && !self.menu_open
        {
            self.scrollbar(self.doc_layout().1)
        } else {
            None
        };
        if self.scroll_hover != bar.is_some() {
            self.scroll_hover = bar.is_some();
            self.dirty = true;
            if self.scroll_hover {
                self.hovered_link = None;
                self.hovered_btn = None;
            } else {
                self.last_scroll = Some(Instant::now());
            }
        }
        bar
    }

    fn hit_test(&self, lx: f64, ly: f64) -> HitZone {
        if !self.csd_active() {
            return HitZone::Client;
        }
        let pw = self.phys_w() as f64;
        let ph = self.phys_h() as f64;
        let px = lx * self.scale_f();
        let py = ly * self.scale_f();

        if !self.maximized {
            let grab = self.scale_px(CSD_RESIZE_GRAB).max(4) as f64;
            let top_grab = self.scale_px(3).max(2) as f64;
            let left = px < grab;
            let right = px >= pw - grab;
            let top = py < top_grab;
            let bottom = py >= ph - grab;

            let edge = match (top, bottom, left, right) {
                (true, _, true, _) => Some(xdg_toplevel::ResizeEdge::TopLeft),
                (true, _, _, true) => Some(xdg_toplevel::ResizeEdge::TopRight),
                (_, true, true, _) => Some(xdg_toplevel::ResizeEdge::BottomLeft),
                (_, true, _, true) => Some(xdg_toplevel::ResizeEdge::BottomRight),
                (true, _, _, _) => Some(xdg_toplevel::ResizeEdge::Top),
                (_, true, _, _) => Some(xdg_toplevel::ResizeEdge::Bottom),
                (_, _, true, _) => Some(xdg_toplevel::ResizeEdge::Left),
                (_, _, _, true) => Some(xdg_toplevel::ResizeEdge::Right),
                _ => None,
            };
            if let Some(e) = edge {
                return HitZone::Resize(e);
            }
        }

        let th = self.csd_h_phys();
        if py < th as f64 {
            if let Some(btn) = self.csd_layout().hit_test(px, th) {
                return HitZone::Button(btn);
            }
            return HitZone::Titlebar;
        }

        HitZone::Client
    }

    fn cursor_for_zone(zone: HitZone) -> CursorShape {
        match zone {
            HitZone::Client | HitZone::Titlebar | HitZone::Button(_) => CursorShape::Default,
            HitZone::Resize(edge) => match edge {
                xdg_toplevel::ResizeEdge::Top => CursorShape::ResizeN,
                xdg_toplevel::ResizeEdge::Bottom => CursorShape::ResizeS,
                xdg_toplevel::ResizeEdge::Left => CursorShape::ResizeW,
                xdg_toplevel::ResizeEdge::Right => CursorShape::ResizeE,
                xdg_toplevel::ResizeEdge::TopLeft => CursorShape::ResizeNW,
                xdg_toplevel::ResizeEdge::TopRight => CursorShape::ResizeNE,
                xdg_toplevel::ResizeEdge::BottomLeft => CursorShape::ResizeSW,
                xdg_toplevel::ResizeEdge::BottomRight => CursorShape::ResizeSE,
                _ => CursorShape::Default,
            },
        }
    }

    fn set_cursor_shape(&mut self, shape: CursorShape) {
        if self.current_cursor == Some(shape) {
            return;
        }
        let Some(dev) = &self.cursor_shape_dev else {
            return;
        };
        let s = match shape {
            CursorShape::Default => wp_cursor_shape_device_v1::Shape::Default,
            CursorShape::Text => wp_cursor_shape_device_v1::Shape::Text,
            CursorShape::Pointer => wp_cursor_shape_device_v1::Shape::Pointer,
            CursorShape::Grabbing => wp_cursor_shape_device_v1::Shape::Grabbing,
            CursorShape::ResizeN => wp_cursor_shape_device_v1::Shape::NResize,
            CursorShape::ResizeS => wp_cursor_shape_device_v1::Shape::SResize,
            CursorShape::ResizeE => wp_cursor_shape_device_v1::Shape::EResize,
            CursorShape::ResizeW => wp_cursor_shape_device_v1::Shape::WResize,
            CursorShape::ResizeNW => wp_cursor_shape_device_v1::Shape::NwResize,
            CursorShape::ResizeNE => wp_cursor_shape_device_v1::Shape::NeResize,
            CursorShape::ResizeSW => wp_cursor_shape_device_v1::Shape::SwResize,
            CursorShape::ResizeSE => wp_cursor_shape_device_v1::Shape::SeResize,
        };
        dev.set_shape(self.pointer_serial, s);
        self.current_cursor = Some(shape);
    }

    fn reset_repeat(&mut self) {
        self.repeat.timeout_ms = -1;
        self.repeat.key = 0;
        self.repeat.sym = KEY_NO_SYMBOL;
        self.repeat.ch = None;
    }

    fn handle_repeat(&mut self, qh: &QueueHandle<Self>) {
        if self.repeat.timeout_ms < 0 {
            return;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.repeat.last_tick).as_millis() as i32;
        if elapsed < self.repeat.timeout_ms {
            self.repeat.timeout_ms -= elapsed;
            self.repeat.last_tick = now;
            return;
        }
        self.repeat.last_tick = now;
        self.repeat.timeout_ms = self.repeat.interval_ms;

        let sym = self.repeat.sym;
        let ch = self.repeat.ch;
        let mods = self.xkb.mods;
        if sym != KEY_NO_SYMBOL {
            self.handle_key(sym, mods, ch, qh);
        }
    }

    fn status_h_phys(&self) -> usize {
        if self.prompt == PromptMode::None && (self.csd_active() || self.fullscreen) {
            return 0;
        }
        ((STATUS_BAR_H as f64) * (self.ui.text_scale as f64) * self.scale_f()).round() as usize
    }

    fn viewport_rect_phys(&self) -> (usize, usize, usize, usize) {
        let bw = self.csd_border_phys();
        let top = self.csd_h_phys();
        let bot = self.phys_h().saturating_sub(self.status_h_phys() + bw);
        let w = self.phys_w().saturating_sub(bw * 2);
        let h = bot.saturating_sub(top);
        (bw, top, w, h)
    }

    fn toggle_menu(&mut self) {
        self.menu_open = !self.menu_open;
        self.menu_hovered = None;
        self.menu_reloaded = false;
        self.dirty = true;
    }

    fn close_menu(&mut self) {
        if self.menu_open {
            self.toggle_menu();
        }
    }

    fn menu_layout(&self) -> Option<MenuLayout> {
        if !self.menu_open {
            return None;
        }
        let top_y = self.csd_h_phys();
        let ui_scale = (self.scale_120 as f32 * self.ui.text_scale)
            .round()
            .max(60.0) as i32;
        MenuLayout::compute(self.phys_w(), self.phys_h(), top_y, ui_scale)
    }

    fn apply_menu_action(&mut self, act: MenuAction) {
        match act {
            MenuAction::ZoomDec => {
                self.zoom_step(-1);
                self.menu_reloaded = false;
            }
            MenuAction::ZoomInc => {
                self.zoom_step(1);
                self.menu_reloaded = false;
            }
            MenuAction::FitPrev | MenuAction::FitNext => {
                self.fit_mode = match self.fit_mode {
                    FitMode::Width => FitMode::Page,
                    FitMode::Page | FitMode::Custom => FitMode::Width,
                };
                self.scroll_x = 0.0;
                self.clamp_scroll();
                self.request_current_and_neighbors();
                self.menu_reloaded = false;
                self.dirty = true;
            }
            MenuAction::PagePrev => {
                self.goto_page(self.page.saturating_sub(1));
                self.menu_reloaded = false;
            }
            MenuAction::PageNext => {
                self.goto_page(self.page + 1);
                self.menu_reloaded = false;
            }
            MenuAction::ThemePrev | MenuAction::ThemeNext => {
                self.invert = !self.invert;
                self.menu_reloaded = false;
                self.dirty = true;
            }
            MenuAction::Reload => {
                self.reload_all();
                self.menu_reloaded = true;
                self.dirty = true;
            }
        }
    }

    fn page_gap_phys(&self) -> usize {
        self.scale_px(8).max(4) as usize
    }

    fn page_pad_phys(&self) -> usize {
        self.scale_px(6).max(2) as usize
    }

    /// Compute vertical continuous layout for all pages: `(pages, total_h, max_page_w)` in physical px.
    fn doc_layout(&self) -> (Vec<PageBox>, usize, usize) {
        let (_, _, vw, vh) = self.viewport_rect_phys();
        let pad = self.page_pad_phys().min(vw / 16);
        let avail_w = vw.saturating_sub(pad * 2).max(32) as f64;
        let avail_h = vh.saturating_sub(pad * 2).max(32) as f64;
        let gap = self.page_gap_phys() as i32;

        let count = self.doc.page_count.max(1);
        let mut pages = Vec::with_capacity(count);
        let mut y = pad as i32;
        let mut max_w = 0usize;

        for p in 1..=count {
            let sz = self.doc.page_size(p);
            let px_per_pt = match self.fit_mode {
                FitMode::Width => avail_w / sz.width_pt,
                FitMode::Page => (avail_w / sz.width_pt).min(avail_h / sz.height_pt),
                FitMode::Custom => (96.0 / 72.0) * self.scale_f() * self.zoom,
            };
            let w = (sz.width_pt * px_per_pt).round().max(16.0) as usize;
            let h = (sz.height_pt * px_per_pt).round().max(16.0) as usize;
            let raw_dpi = (px_per_pt * 72.0).round().clamp(36.0, 480.0) as u32;
            let dpi = (((raw_dpi + 3) / 6) * 6).max(36);
            max_w = max_w.max(w);
            pages.push(PageBox {
                page: p,
                top_y: y,
                w,
                h,
                dpi,
            });
            y += h as i32 + gap;
        }

        let total_h = (y - gap + pad as i32).max(0) as usize;
        (pages, total_h, max_w)
    }

    fn page_screen_origin(&self, pb: &PageBox, total_h: usize, max_w: usize) -> (i32, i32) {
        let (vx, vy, vw, vh) = self.viewport_rect_phys();
        let x = if max_w <= vw {
            vx as i32 + ((vw - pb.w) / 2) as i32
        } else {
            vx as i32 + ((max_w - pb.w) / 2) as i32
                - ((self.scroll_x * self.scale_f()).round() as i32)
        };
        let y = if total_h <= vh {
            vy as i32 + ((vh - total_h) / 2) as i32 + pb.top_y
        } else {
            vy as i32 + pb.top_y - ((self.scroll_y * self.scale_f()).round() as i32)
        };
        (x, y)
    }

    fn sync_current_page(&mut self, pages: &[PageBox]) {
        let (_, _, _, vh) = self.viewport_rect_phys();
        let mid_y = (self.scroll_y * self.scale_f()).round() as i32 + (vh / 2) as i32;
        let mut best = self.page.clamp(1, pages.len().max(1));
        for pb in pages {
            if pb.top_y <= mid_y {
                best = pb.page;
            } else {
                break;
            }
        }
        self.page = best;
    }

    fn current_zoom_pct(&self) -> u32 {
        if self.fit_mode == FitMode::Custom {
            return (self.zoom * 100.0).round().max(1.0) as u32;
        }
        let sz = self.doc.page_size(self.page);
        let (pages, _, _) = self.doc_layout();
        let pb = pages
            .get(self.page.saturating_sub(1))
            .copied()
            .unwrap_or(PageBox {
                page: 1,
                top_y: 0,
                w: 100,
                h: 100,
                dpi: 96,
            });
        let eff = ((pb.w as f64) / sz.width_pt) / ((96.0 / 72.0) * self.scale_f());
        (eff * 100.0).round().max(1.0) as u32
    }

    fn clamp_scroll(&mut self) {
        let (pages, total_h, max_w) = self.doc_layout();
        let (_, _, vw, vh) = self.viewport_rect_phys();
        let s = self.scale_f();
        let max_x = (max_w.saturating_sub(vw) as f64) / s;
        let max_y = (total_h.saturating_sub(vh) as f64) / s;
        self.scroll_x = self.scroll_x.clamp(0.0, max_x);
        self.scroll_y = self.scroll_y.clamp(0.0, max_y);
        self.sync_current_page(&pages);
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
        self.dirty = true;
    }

    fn request_current_and_neighbors(&mut self) {
        let (pages, total_h, max_w) = self.doc_layout();
        let (_, vy, _, vh) = self.viewport_rect_phys();
        let clip_y0 = vy as i32;
        let clip_y1 = (vy + vh) as i32;

        let mut first_vis: Option<usize> = None;
        let mut last_vis: Option<usize> = None;
        for (i, pb) in pages.iter().enumerate() {
            let (_, oy) = self.page_screen_origin(pb, total_h, max_w);
            if oy + pb.h as i32 > clip_y0 && oy < clip_y1 {
                if first_vis.is_none() {
                    first_vis = Some(i);
                }
                last_vis = Some(i);
                self.doc.request_render(pb.page, pb.dpi, true);
            }
        }
        let first = first_vis.unwrap_or_else(|| self.page.saturating_sub(1));
        let last = last_vis.unwrap_or(first);
        if first > 0 {
            let pb = pages[first - 1];
            self.doc.request_render(pb.page, pb.dpi, false);
        }
        if last + 1 < pages.len() {
            let pb = pages[last + 1];
            self.doc.request_render(pb.page, pb.dpi, false);
        }
    }

    fn show_match(&mut self, index: usize) {
        let hit = &self.search_matches[index];
        let (pages, _, max_w) = self.doc_layout();
        let pb = &pages[hit.page - 1];
        let sz = self.doc.page_size(hit.page);
        let (_, _, vw, vh) = self.viewport_rect_phys();
        let words = self.doc.cached_page_words(hit.page).unwrap();
        let (mut left, mut top, mut right, mut bottom) =
            (sz.width_pt, sz.height_pt, 0.0_f64, 0.0_f64);
        for (x, y, w, h) in hit.rects(words) {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + w);
            bottom = bottom.max(y + h);
        }
        let x = (max_w - pb.w) as f64 / 2.0 + (left + right) * 0.5 * pb.w as f64 / sz.width_pt;
        let y = pb.top_y as f64 + (top + bottom) * 0.5 * pb.h as f64 / sz.height_pt;
        self.scroll_x = (x - vw as f64 / 2.0) / self.scale_f();
        self.scroll_y = (y - vh as f64 / 2.0) / self.scale_f();
        self.search_idx = index;
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.set_status(format!(
            "Match {}/{} for \"{}\"",
            index + 1,
            self.search_matches.len(),
            self.search_query
        ));
    }

    fn goto_page(&mut self, p: usize) {
        let clamped = p.clamp(1, self.doc.page_count.max(1));
        let (pages, _, _) = self.doc_layout();
        let pad = self.page_pad_phys() as i32;
        let target_y = pages
            .get(clamped - 1)
            .map(|pb| (pb.top_y - pad).max(0) as f64 / self.scale_f())
            .unwrap_or(0.0);
        self.page = clamped;
        self.last_scroll = Some(Instant::now());
        self.scroll_y = target_y;
        self.scroll_x = 0.0;
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.dirty = true;
    }

    fn scroll_by(&mut self, dx_logical: f64, dy_logical: f64) {
        let (pages, total_h, max_w) = self.doc_layout();
        let (_, _, vw, vh) = self.viewport_rect_phys();
        let s = self.scale_f();
        let max_y = (total_h.saturating_sub(vh) as f64) / s;
        let max_x = (max_w.saturating_sub(vw) as f64) / s;

        let new_x = (self.scroll_x + dx_logical).clamp(0.0, max_x);
        let new_y = (self.scroll_y + dy_logical).clamp(0.0, max_y);
        if (new_x - self.scroll_x).abs() > 0.01 || (new_y - self.scroll_y).abs() > 0.01 {
            let old_page = self.page;
            self.scroll_x = new_x;
            self.last_scroll = Some(Instant::now());
            self.scroll_y = new_y;
            self.sync_current_page(&pages);
            if self.page != old_page {
                self.request_current_and_neighbors();
            }
            self.dirty = true;
        }
    }

    fn set_zoom(&mut self, new_zoom: f64) {
        let (_, old_total_h, _) = self.doc_layout();
        let old_ratio = if old_total_h > 0 {
            (self.scroll_y * self.scale_f()) / (old_total_h as f64)
        } else {
            0.0
        };
        self.fit_mode = FitMode::Custom;
        self.zoom = new_zoom.clamp(0.25, 6.0);
        let (_, new_total_h, _) = self.doc_layout();
        self.scroll_y = (old_ratio * (new_total_h as f64)) / self.scale_f();
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.dirty = true;
    }

    fn zoom_by(&mut self, factor: f64) {
        let base = if self.fit_mode == FitMode::Custom {
            self.zoom
        } else {
            let sz = self.doc.page_size(self.page);
            let (pages, _, _) = self.doc_layout();
            let pw = pages
                .get(self.page.saturating_sub(1))
                .map(|pb| pb.w)
                .unwrap_or(612);
            ((pw as f64) / sz.width_pt) / ((96.0 / 72.0) * self.scale_f())
        };
        self.set_zoom(base * factor);
    }

    fn zoom_step(&mut self, delta_pct: i32) {
        let cur_pct = self.current_zoom_pct() as i32;
        let next_pct = (cur_pct + delta_pct).clamp(25, 600);
        self.set_zoom((next_pct as f64) / 100.0);
    }

    fn reload_all(&mut self) {
        match self.doc.reload() {
            Ok(()) => self.after_reload(),
            Err(err) => self.set_status(err),
        }
    }

    fn after_reload(&mut self) {
        self.page = self.page.min(self.doc.page_count);
        self.selection = None;
        self.sel_anchor = None;
        self.selecting = false;
        self.hovered_link = None;
        self.pressed_link = None;
        self.highlight = None;
        self.search_query.clear();
        self.search_matches.clear();
        self.search_idx = 0;
        self.synctex = SyncTex::load_for_pdf(&self.doc.path);
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.set_status("Reloaded");
    }

    fn point_to_page_pt(&self, lx: f64, ly: f64) -> Option<(usize, f64, f64)> {
        let px = lx * self.scale_f();
        let py = ly * self.scale_f();
        let (pages, total_h, max_w) = self.doc_layout();
        for pb in &pages {
            let (ox, oy) = self.page_screen_origin(pb, total_h, max_w);
            let rel_x = px - ox as f64;
            let rel_y = py - oy as f64;
            if rel_x >= 0.0 && rel_y >= 0.0 && rel_x <= pb.w as f64 && rel_y <= pb.h as f64 {
                let sz = self.doc.page_size(pb.page);
                let x_pt = (rel_x / pb.w as f64) * sz.width_pt;
                let y_pt = (rel_y / pb.h as f64) * sz.height_pt;
                return Some((pb.page, x_pt, y_pt));
            }
        }
        None
    }

    fn hit_test_word(&mut self, lx: f64, ly: f64, exact_only: bool) -> Option<(usize, usize)> {
        let (page, x_pt, y_pt) = self.point_to_page_pt(lx, ly)?;
        let words = self.doc.page_words(page);
        if words.is_empty() {
            return None;
        }
        // Direct hit (with small 2pt padding).
        for (i, w) in words.iter().enumerate() {
            if x_pt >= w.x_pt - 2.0
                && x_pt <= w.x_pt + w.w_pt + 2.0
                && y_pt >= w.y_pt - 2.0
                && y_pt <= w.y_pt + w.h_pt + 2.0
            {
                return Some((page, i));
            }
        }
        if exact_only {
            return None;
        }
        // Nearest word (heavily weighting vertical distance so dragging along a line stays on that line).
        let mut best_i = 0;
        let mut best_score = f64::INFINITY;
        for (i, w) in words.iter().enumerate() {
            let dx = if x_pt < w.x_pt {
                w.x_pt - x_pt
            } else if x_pt > w.x_pt + w.w_pt {
                x_pt - (w.x_pt + w.w_pt)
            } else {
                0.0
            };
            let dy = if y_pt < w.y_pt {
                w.y_pt - y_pt
            } else if y_pt > w.y_pt + w.h_pt {
                y_pt - (w.y_pt + w.h_pt)
            } else {
                0.0
            };
            let score = dy * 8.0 + dx;
            if score < best_score {
                best_score = score;
                best_i = i;
            }
        }
        Some((page, best_i))
    }

    fn is_over_cached_word(&self, lx: f64, ly: f64) -> bool {
        let Some((page, x_pt, y_pt)) = self.point_to_page_pt(lx, ly) else {
            return false;
        };
        let Some(words) = self.doc.cached_page_words(page) else {
            return false;
        };
        words.iter().any(|w| {
            x_pt >= w.x_pt - 2.0
                && x_pt <= w.x_pt + w.w_pt + 2.0
                && y_pt >= w.y_pt - 2.0
                && y_pt <= w.y_pt + w.h_pt + 2.0
        })
    }

    fn hit_test_link(&mut self, lx: f64, ly: f64) -> Option<LinkTarget> {
        let (page, x_pt, y_pt) = self.point_to_page_pt(lx, ly)?;
        let links = self.doc.page_links(page);
        links
            .iter()
            .find(|l| {
                x_pt >= l.x_pt
                    && x_pt <= l.x_pt + l.w_pt
                    && y_pt >= l.y_pt
                    && y_pt <= l.y_pt + l.h_pt
            })
            .map(|l| l.target.clone())
    }

    fn goto_page_at(&mut self, target_page: usize, y_pt: Option<f64>, record_history: bool) {
        if record_history {
            self.jump_back.push((self.page, self.scroll_y));
            if self.jump_back.len() > 64 {
                self.jump_back.remove(0);
            }
            self.jump_forward.clear();
        }
        let clamped = target_page.clamp(1, self.doc.page_count.max(1));
        let (pages, _, _) = self.doc_layout();
        if let Some(pb) = pages.get(clamped - 1) {
            let target_y_phys = if let Some(y) = y_pt {
                let sz = self.doc.page_size(clamped);
                let frac = if sz.height_pt > 0.0 {
                    (y / sz.height_pt).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (pb.top_y as f64 + frac * (pb.h as f64) - 16.0 * self.scale_f()).max(0.0)
            } else {
                let pad = self.page_pad_phys() as i32;
                (pb.top_y - pad).max(0) as f64
            };
            self.page = clamped;
            self.scroll_y = target_y_phys / self.scale_f();
            self.scroll_x = 0.0;
            self.clamp_scroll();
            self.request_current_and_neighbors();
            self.dirty = true;
        }
    }

    fn jump_history_back(&mut self) {
        let Some((page, scroll_y)) = self.jump_back.pop() else {
            return;
        };
        self.jump_forward.push((self.page, self.scroll_y));
        self.page = page.clamp(1, self.doc.page_count.max(1));
        self.scroll_y = scroll_y;
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.set_status(format!("Back -> p.{}", self.page));
    }

    fn jump_history_forward(&mut self) {
        let Some((page, scroll_y)) = self.jump_forward.pop() else {
            return;
        };
        self.jump_back.push((self.page, self.scroll_y));
        self.page = page.clamp(1, self.doc.page_count.max(1));
        self.scroll_y = scroll_y;
        self.clamp_scroll();
        self.request_current_and_neighbors();
        self.set_status(format!("Forward -> p.{}", self.page));
    }

    fn open_link(&mut self, target: LinkTarget) {
        match target {
            LinkTarget::Uri(uri) => self.open_external(Path::new(&uri)),
            LinkTarget::RemoteFile { path, .. } => {
                let dir = self.doc.path.parent().unwrap_or(Path::new("."));
                self.open_external(&dir.join(path));
            }
            LinkTarget::GotoPage { page, y_pt } => {
                self.goto_page_at(page, y_pt, true);
                self.set_status(format!("-> Page {}", self.page));
            }
            LinkTarget::NamedAction(name) => match name.as_str() {
                "NextPage" => self.goto_page(self.page + 1),
                "PrevPage" => self.goto_page(self.page.saturating_sub(1)),
                "FirstPage" => self.goto_page_at(1, None, true),
                "LastPage" => self.goto_page_at(self.doc.page_count, None, true),
                "GoBack" => self.jump_history_back(),
                "GoForward" => self.jump_history_forward(),
                _ => self.set_status(format!("Unsupported action: {name}")),
            },
        }
    }

    fn open_external(&mut self, path: &Path) {
        match launch(Command::new("xdg-open").arg(path)) {
            Ok(()) => self.set_status(format!("Opening {}", path.display())),
            Err(e) => self.set_status(format!("Failed to open link: {e}")),
        }
    }

    fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let words = self.doc.cached_page_words(sel.page)?;
        let txt = join_selected_words(words, sel.anchor, sel.focus);
        (!txt.is_empty()).then_some(txt)
    }

    fn d_copy_text(&mut self, text: String, serial: u32, qh: &QueueHandle<Self>) {
        if text.is_empty() {
            return;
        }
        self.d_uncopy();
        let (Some(dm), Some(dd)) = (&self.data_device_mgr, &self.data_device) else {
            return;
        };
        self.copy_data = text;
        let src = dm.create_data_source(qh, ());
        src.offer("text/plain;charset=utf-8".into());
        src.offer("UTF8_STRING".into());
        src.offer("text/plain".into());
        dd.set_selection(Some(&src), serial);
        self.data_source = Some(src);
    }

    fn d_uncopy(&mut self) {
        if let Some(src) = self.data_source.take() {
            src.destroy();
        }
        self.copy_data.clear();
    }

    fn ps_copy_text(&mut self, text: String, serial: u32, qh: &QueueHandle<Self>) {
        if text.is_empty() {
            return;
        }
        self.ps_uncopy();
        let (Some(pm), Some(pd)) = (&self.ps_device_mgr, &self.ps_device) else {
            return;
        };
        self.ps_copy_data = text;
        let src = pm.create_source(qh, ());
        src.offer("text/plain;charset=utf-8".into());
        src.offer("UTF8_STRING".into());
        src.offer("text/plain".into());
        pd.set_selection(Some(&src), serial);
        self.ps_source = Some(src);
    }

    fn ps_uncopy(&mut self) {
        if let Some(src) = self.ps_source.take() {
            src.destroy();
        }
        self.ps_copy_data.clear();
    }

    fn copy_selection(&mut self, qh: &QueueHandle<Self>) {
        if let Some(txt) = self.selected_text() {
            let n = txt.chars().count();
            self.d_copy_text(txt, self.last_input_serial, qh);
            self.set_status(format!("Copied {n} chars"));
        }
    }

    fn apply_forward_sync(&mut self, file: &Path, line: usize) {
        if self.synctex.is_none() {
            self.synctex = SyncTex::load_for_pdf(&self.doc.path);
        }
        let Some(st) = &self.synctex else {
            self.set_status("No .synctex.gz found");
            return;
        };
        if let Some(res) = st.forward(file, line) {
            self.page = res.page.clamp(1, self.doc.page_count.max(1));
            let (pages, _, _) = self.doc_layout();
            let pb = pages[self.page - 1];
            let sz = self.doc.page_size(self.page);
            let (_, _, _, vh) = self.viewport_rect_phys();
            let target_y_phys = pb.top_y as f64 + (res.y_pt / sz.height_pt) * (pb.h as f64);
            let desired_top = (target_y_phys - (vh as f64) * 0.35).max(0.0);
            self.scroll_y = desired_top / self.scale_f();
            self.clamp_scroll();
            self.highlight = Some(SyncHighlight {
                rect: res,
                started: Instant::now(),
            });
            self.request_current_and_neighbors();
            self.set_status(format!(
                "SyncTeX: {}:{} -> p.{}",
                file.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                line,
                self.page
            ));
        } else {
            self.set_status(format!("SyncTeX: no match for line {line}"));
        }
    }

    fn handle_inverse_click(&mut self, lx: f64, ly: f64) {
        if self.synctex.is_none() {
            self.synctex = SyncTex::load_for_pdf(&self.doc.path);
        }
        let Some(st) = &self.synctex else {
            self.set_status("No .synctex.gz for inverse search");
            return;
        };

        let px = lx * self.scale_f();
        let py = ly * self.scale_f();
        let (pages, total_h, max_w) = self.doc_layout();
        let mut hit = None;
        for pb in &pages {
            let (ox, oy) = self.page_screen_origin(pb, total_h, max_w);
            let rel_x = px - ox as f64;
            let rel_y = py - oy as f64;
            if rel_x >= 0.0 && rel_y >= 0.0 && rel_x <= pb.w as f64 && rel_y <= pb.h as f64 {
                hit = Some((*pb, rel_x, rel_y));
                break;
            }
        }
        let Some((pb, rel_x, rel_y)) = hit else {
            return;
        };

        let sz = self.doc.page_size(pb.page);
        let x_pt = (rel_x / pb.w as f64) * sz.width_pt;
        let y_pt = (rel_y / pb.h as f64) * sz.height_pt;

        let Some(inv) = st.inverse(pb.page, x_pt, y_pt) else {
            self.set_status("SyncTeX: no source location here");
            return;
        };

        let mut sent = false;
        if let Some(sock) = &self.vmacs_sock {
            sent = send_to_vmacs(sock, &inv.file, inv.line);
        }
        if !sent && let Some(tpl) = &self.synctex_editor {
            let cmd_str = tpl
                .replace("%f", &inv.file.to_string_lossy())
                .replace("%l", &inv.line.to_string());
            if let Err(e) = launch(Command::new("sh").args(["-c", &cmd_str])) {
                self.set_status(format!("Failed to launch editor: {e}"));
                return;
            }
            sent = true;
        }

        let fname = inv
            .file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| inv.file.display().to_string());
        if sent {
            self.set_status(format!("Source -> {fname}:{}", inv.line));
        } else {
            self.set_status(format!("Source: {fname}:{} (no editor linked)", inv.line));
        }
    }

    fn handle_key(&mut self, sym: Keysym, mods: u8, ch: Option<char>, qh: &QueueHandle<Self>) {
        let ctrl = (mods & MOD_CTRL) != 0;
        let alt = (mods & MOD_ALT) != 0;

        if self.menu_open && sym == keys::ESCAPE {
            self.close_menu();
            return;
        }
        if ctrl && ch == Some(',') {
            self.toggle_menu();
            return;
        }

        if self.prompt != PromptMode::None {
            match sym {
                keys::ESCAPE => {
                    self.prompt = PromptMode::None;
                    self.prompt_buf.clear();
                    self.dirty = true;
                }
                keys::RETURN | keys::KP_ENTER => {
                    let mode = self.prompt;
                    let input = std::mem::take(&mut self.prompt_buf);
                    self.prompt = PromptMode::None;
                    match mode {
                        PromptMode::Search => {
                            self.search_query = input.trim().to_owned();
                            self.search_matches = self.doc.search(&self.search_query);
                            self.search_idx = 0;
                            self.status_msg = None;
                            if !self.search_matches.is_empty() {
                                self.show_match(0);
                            } else if !self.search_query.is_empty() {
                                self.set_status(format!("No match for \"{}\"", self.search_query));
                            }
                        }
                        PromptMode::GotoPage => {
                            if let Ok(p) = input.trim().parse::<usize>() {
                                self.goto_page(p);
                            }
                        }
                        PromptMode::None => {}
                    }
                    self.dirty = true;
                }
                keys::BACKSPACE => {
                    self.prompt_buf.pop();
                    self.dirty = true;
                }
                _ => {
                    if ctrl && ch == Some('g') {
                        self.prompt = PromptMode::None;
                        self.prompt_buf.clear();
                        self.dirty = true;
                    } else if !ctrl
                        && !alt
                        && let Some(c) = ch
                        && !c.is_control()
                    {
                        self.prompt_buf.push(c);
                        self.dirty = true;
                    }
                }
            }
            return;
        }

        if ctrl {
            match ch {
                Some('q') => {
                    self.closed = true;
                    return;
                }
                Some('c') | Some('C') => {
                    if self.selection.is_some() {
                        self.copy_selection(qh);
                    }
                    return;
                }
                Some('s') => {
                    self.prompt = PromptMode::Search;
                    self.prompt_buf.clear();
                    self.dirty = true;
                    return;
                }
                Some('n') => {
                    self.scroll_by(0.0, 80.0);
                    return;
                }
                Some('p') => {
                    self.scroll_by(0.0, -80.0);
                    return;
                }
                Some('v') => {
                    self.goto_page(self.page + 1);
                    return;
                }
                Some('=') | Some('+') => {
                    self.zoom_step(1);
                    return;
                }
                Some('-') => {
                    self.zoom_step(-1);
                    return;
                }
                Some('0') => {
                    self.fit_mode = FitMode::Width;
                    self.scroll_x = 0.0;
                    self.clamp_scroll();
                    self.request_current_and_neighbors();
                    self.dirty = true;
                    return;
                }
                _ => {}
            }
        }

        if alt {
            match sym {
                keys::LEFT => {
                    self.jump_history_back();
                    return;
                }
                keys::RIGHT => {
                    self.jump_history_forward();
                    return;
                }
                _ => {}
            }
            match ch {
                Some('v') => {
                    self.goto_page(self.page.saturating_sub(1));
                    return;
                }
                Some('g') => {
                    self.prompt = PromptMode::GotoPage;
                    self.prompt_buf.clear();
                    self.dirty = true;
                    return;
                }
                _ => {}
            }
        }

        match sym {
            keys::DOWN => self.scroll_by(0.0, 80.0),
            keys::UP => self.scroll_by(0.0, -80.0),
            keys::RIGHT => self.scroll_by(80.0, 0.0),
            keys::LEFT => self.scroll_by(-80.0, 0.0),
            keys::PAGE_DOWN => self.goto_page(self.page + 1),
            keys::PAGE_UP | keys::BACKSPACE => self.goto_page(self.page.saturating_sub(1)),
            keys::HOME => self.goto_page(1),
            keys::END => self.goto_page(self.doc.page_count),
            keys::ESCAPE => {
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.search_matches.clear();
                    self.search_idx = 0;
                    self.status_msg = None;
                    self.dirty = true;
                } else if self.selection.take().is_some() {
                    self.dirty = true;
                }
            }
            keys::F11 => {
                if let Some(tl) = &self.xdg_toplevel {
                    if self.fullscreen {
                        tl.unset_fullscreen();
                    } else {
                        tl.set_fullscreen(None);
                    }
                }
            }
            _ => match ch {
                Some('q') => self.closed = true,
                Some('y') => self.copy_selection(qh),
                Some('j') => self.scroll_by(0.0, 80.0),
                Some('k') => self.scroll_by(0.0, -80.0),
                Some('l') => self.scroll_by(80.0, 0.0),
                Some('h') => self.scroll_by(-80.0, 0.0),
                Some(' ') => self.goto_page(self.page + 1),
                Some('n' | 'N') if !self.search_matches.is_empty() => {
                    let count = self.search_matches.len();
                    let step = if ch == Some('n') { 1 } else { count - 1 };
                    self.show_match((self.search_idx + step) % count);
                }
                Some('n') => self.goto_page(self.page + 1),
                Some('p') => self.goto_page(self.page.saturating_sub(1)),
                Some('g') => self.goto_page(1),
                Some('G') => self.goto_page(self.doc.page_count),
                Some('+') | Some('=') => self.zoom_step(1),
                Some('-') => self.zoom_step(-1),
                Some('0') | Some('w') => {
                    self.fit_mode = FitMode::Width;
                    self.scroll_x = 0.0;
                    self.clamp_scroll();
                    self.request_current_and_neighbors();
                    self.dirty = true;
                }
                Some('f') => {
                    self.fit_mode = FitMode::Page;
                    self.scroll_x = 0.0;
                    self.scroll_y = 0.0;
                    self.request_current_and_neighbors();
                    self.dirty = true;
                }
                Some('i') => {
                    self.invert = !self.invert;
                    self.dirty = true;
                }
                Some('r') => self.reload_all(),
                Some('/') => {
                    self.prompt = PromptMode::Search;
                    self.prompt_buf.clear();
                    self.dirty = true;
                }
                Some(':') => {
                    self.prompt = PromptMode::GotoPage;
                    self.prompt_buf.clear();
                    self.dirty = true;
                }
                _ => {}
            },
        }
    }

    fn poll_ipc(&mut self) {
        let cmds = match &self.ipc {
            Some(s) => s.poll_commands(),
            None => return,
        };
        for cmd in cmds {
            match cmd {
                IpcCommand::SetVmacsSock(sock) => {
                    self.vmacs_sock = Some(sock);
                }
                IpcCommand::Reload => {
                    self.reload_all();
                }
                IpcCommand::Sync { file, line } => {
                    // Refresh PDF & SyncTeX if changed on disk before jumping.
                    if self.doc.check_file_changed(true) {
                        self.after_reload();
                    } else {
                        self.synctex = SyncTex::load_for_pdf(&self.doc.path);
                    }
                    self.apply_forward_sync(&file, line);
                }
            }
        }
    }

    fn draw_if_needed(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured || !self.dirty || self.frame_pending {
            return;
        }
        let Some(surface) = self.surface.clone() else {
            return;
        };
        let Some(shm) = self.shm.clone() else {
            return;
        };

        let pw = self.phys_w();
        let ph = self.phys_h();
        let slot_idx = if !self.buffers[0].busy {
            0
        } else if !self.buffers[1].busy {
            1
        } else {
            return;
        };

        if self.buffers[slot_idx].width != pw || self.buffers[slot_idx].height != ph {
            self.buffers[slot_idx].reset();
            let Ok((mem, fd, stride)) = ShmMemory::allocate(pw, ph) else {
                return;
            };
            let pool: wl_shm_pool::WlShmPool =
                shm.create_pool(fd.as_fd(), (stride * ph) as i32, qh, ());
            let wl_buf = pool.create_buffer(
                0,
                pw as i32,
                ph as i32,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                slot_idx,
            );
            pool.destroy();
            self.buffers[slot_idx] = BufferSlot {
                wl_buf: Some(wl_buf),
                mem: Some(mem),
                width: pw,
                height: ph,
                busy: false,
            };
        }

        // Gather metrics before borrowing buffer pixels mutably.
        let (pages, total_h, max_w) = self.doc_layout();
        let csd_h = self.csd_h_phys();
        let csd_border = self.csd_border_phys();
        let status_h = self.status_h_phys();
        let clip_y0 = csd_h;
        let clip_y1 = ph.saturating_sub(status_h + csd_border);
        let scale = self.scale_f();
        let invert = self.invert;
        let theme = self.theme;
        let target_dpi = pages
            .get(self.page.saturating_sub(1))
            .map(|p| p.dpi)
            .unwrap_or(96);

        // Collect all visible pages and request renders for any missing/stale ones.
        let mut visible_pages = Vec::new();
        for pb in &pages {
            let (ox, oy) = self.page_screen_origin(pb, total_h, max_w);
            if oy + pb.h as i32 > clip_y0 as i32 && oy < clip_y1 as i32 {
                let cached = self
                    .doc
                    .get_cached(pb.page, pb.dpi)
                    .map(|(img, exact)| (img.clone(), exact));
                if self.resize_settled_at.is_none()
                    && cached.as_ref().is_none_or(|(_, exact)| !exact)
                {
                    self.doc.request_render(pb.page, pb.dpi, true);
                }
                visible_pages.push((*pb, ox, oy, cached));
            }
        }

        // Collect selection highlight rectangles for visible pages.
        let mut sel_rects = Vec::new();
        if let Some(sel) = self.selection
            && let Some((pb, ox, oy, _)) = visible_pages
                .iter()
                .find(|(pb, _, _, _)| pb.page == sel.page)
            && let Some(words) = self.doc.cached_page_words(sel.page)
            && !words.is_empty()
        {
            let sz = self.doc.page_size(pb.page);
            let lo = sel.anchor.min(sel.focus).min(words.len() - 1);
            let hi = sel.anchor.max(sel.focus).min(words.len() - 1);
            for w in &words[lo..=hi] {
                let sx = *ox + ((w.x_pt / sz.width_pt) * pb.w as f64).round() as i32;
                let sy = *oy + ((w.y_pt / sz.height_pt) * pb.h as f64).round() as i32;
                let sw = ((w.w_pt / sz.width_pt) * pb.w as f64).round().max(2.0) as i32;
                let sh = ((w.h_pt / sz.height_pt) * pb.h as f64).round().max(2.0) as i32;
                sel_rects.push((sx, sy, sw, sh));
            }
        }

        // Compute highlight alpha if active and on a visible page.
        let hl_draw = self.highlight.as_ref().and_then(|hl| {
            let elapsed = hl.started.elapsed().as_millis();
            if elapsed >= HIGHLIGHT_MS {
                return None;
            }
            let (pb, ox, oy, _) = visible_pages
                .iter()
                .find(|(pb, _, _, _)| pb.page == hl.rect.page)?;
            let sz = self.doc.page_size(pb.page);
            let frac = 1.0 - (elapsed as f64 / HIGHLIGHT_MS as f64);
            let alpha = (frac * 110.0) as u8;
            let hx = *ox + ((hl.rect.x_pt / sz.width_pt) * pb.w as f64).round() as i32;
            let hy = *oy + ((hl.rect.y_pt / sz.height_pt) * pb.h as f64).round() as i32;
            let hw = ((hl.rect.w_pt / sz.width_pt) * pb.w as f64)
                .round()
                .max(16.0) as i32;
            let hh = ((hl.rect.h_pt / sz.height_pt) * pb.h as f64)
                .round()
                .max(12.0) as i32;
            Some((hx, hy, hw, hh, alpha))
        });

        let font_px = (13.0 * self.ui.text_scale as f64 * scale).round() as i32;
        self.font.rescale(font_px);

        let fname = self
            .doc
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "vue".into());

        let hover = self.hovered_link.as_ref().map(|link| {
            if link_enabled(link, MOD_CTRL) {
                format!("Ctrl+click  {}", link.display_label())
            } else {
                link.display_label()
            }
        });
        let left_text = match self.prompt {
            PromptMode::Search => format!("/{}_", self.prompt_buf),
            PromptMode::GotoPage => format!("Goto page: {}_", self.prompt_buf),
            PromptMode::None => {
                if let Some((msg, _)) = &self.status_msg {
                    msg.clone()
                } else if let Some(link) = &hover {
                    link.clone()
                } else {
                    fname.clone()
                }
            }
        };
        let sync_tag = if self.synctex.is_some() {
            "  [SyncTeX]"
        } else {
            ""
        };
        let inv_tag = if self.invert { "  [Dark]" } else { "" };
        let right_text = format!(
            "Page {}/{}  {}dpi{}{}",
            self.page, self.doc.page_count, target_dpi, sync_tag, inv_tag
        );

        let csd_layout = (self.csd_active() && csd_h > 0).then(|| self.csd_layout());
        let menu_layout = self.menu_layout();
        let zoom_pct = self.current_zoom_pct();
        let fit_label = match self.fit_mode {
            FitMode::Width => "Width",
            FitMode::Page => "Page",
            FitMode::Custom => "Custom",
        };

        let active_bar = self.scroll_hover || self.scroll_grab.is_some();
        let bar = self.scrollbar(total_h);
        let scroll_right = self.scroll_right();
        let pixels = self.buffers[slot_idx].mem.as_mut().unwrap().pixels_mut();
        pixels.fill(theme.canvas_bg);

        // Draw all visible pages continuously.
        let page_bg = if invert { PAGE_BG_DARK } else { PAGE_BG_LIGHT };
        for (pb, ox, oy, cached) in &visible_pages {
            let y0 = (*oy).max(clip_y0 as i32);
            let y1 = (*oy + pb.h as i32).min(clip_y1 as i32);
            if y1 > y0 {
                fill_rect(pixels, pw, ph, (*ox, y0), (pb.w as i32, y1 - y0), page_bg);
            }
            if let Some((img, _)) = cached {
                blit_page(
                    pixels, pw, ph, clip_y0, clip_y1, img, *ox, *oy, pb.w, pb.h, invert,
                );
            }
        }

        for (pb, ox, oy, _) in &visible_pages {
            let first = self.search_matches.partition_point(|m| m.page < pb.page);
            let Some(words) = self.doc.cached_page_words(pb.page) else {
                continue;
            };
            let sz = self.doc.page_size(pb.page);
            let dx = pb.w as f64 / sz.width_pt;
            let dy = pb.h as f64 / sz.height_pt;
            for (idx, hit) in self
                .search_matches
                .iter()
                .enumerate()
                .skip(first)
                .take_while(|(_, m)| m.page == pb.page)
            {
                let (color, alpha) = if idx == self.search_idx {
                    (0xff7800, 155)
                } else {
                    (0xffdf00, 105)
                };
                for (x, y, w, h) in hit.rects(words) {
                    let x = ox + (x * dx).round() as i32;
                    let y = oy + (y * dy).round() as i32;
                    let y0 = y.max(clip_y0 as i32);
                    let y1 = (y + (h * dy).ceil() as i32).min(clip_y1 as i32);
                    if y1 > y0 {
                        blend_rect(
                            pixels,
                            pw,
                            ph,
                            (x, y0),
                            ((w * dx).ceil().max(2.0) as i32, y1 - y0),
                            color,
                            alpha,
                        );
                    }
                }
            }
        }

        // Draw text selection highlights.
        for (sx, sy, sw, sh) in sel_rects {
            let y0 = sy.max(clip_y0 as i32);
            let y1 = (sy + sh).min(clip_y1 as i32);
            if y1 > y0 {
                blend_rect(
                    pixels,
                    pw,
                    ph,
                    (sx - 1, y0),
                    (sw + 2, y1 - y0),
                    0x3584E4,
                    90,
                );
            }
        }

        // Draw SyncTeX highlight flash.
        if let Some((hx, hy, hw, hh, alpha)) = hl_draw
            && hy + hh > clip_y0 as i32
            && hy < clip_y1 as i32
        {
            blend_rect(
                pixels,
                pw,
                ph,
                (hx - 4, hy - 2),
                (hw + 8, hh + 4),
                0xFFCC00,
                alpha,
            );
        }

        if let Some(bar) = bar
            && (active_bar || self.last_scroll.is_some())
        {
            let fade = if active_bar {
                1.0
            } else {
                let remaining =
                    SCROLL_END_MS.saturating_sub(self.last_scroll.unwrap().elapsed().as_millis());
                (remaining as f64 / (SCROLL_END_MS - SCROLL_HOLD_MS) as f64).min(1.0)
            };
            let width = ((if active_bar { 9.0 } else { 5.0 }) * scale).round() as i32;
            let x = scroll_right - width - (2.0 * scale).round() as i32;
            let y = clip_y0 as i32 + bar.top;
            blend_rect(
                pixels,
                pw,
                ph,
                (x, y),
                (width, bar.height),
                0x888888,
                (210.0 * fade) as u8,
            );
        }

        let titlebar_info = if let Some((msg, _)) = &self.status_msg {
            format!("{msg}  ·  {}/{}", self.page, self.doc.page_count)
        } else if let Some(link) = &hover {
            format!("{link}  ·  {}/{}", self.page, self.doc.page_count)
        } else {
            right_text.clone()
        };

        // Draw bottom status bar only when needed (prompt open, or non-CSD windowed mode).
        if status_h > 0 {
            let bar_y = clip_y1 as i32;
            let bar_x = csd_border as i32;
            let bar_w = pw.saturating_sub(csd_border * 2) as i32;
            fill_rect(
                pixels,
                pw,
                ph,
                (bar_x, bar_y),
                (bar_w, status_h as i32),
                theme.bar_bg,
            );
            fill_rect(
                pixels,
                pw,
                ph,
                (bar_x, bar_y),
                (bar_w, csd_border.max(1) as i32),
                theme.bar_border,
            );
            let text_y = bar_y + ((status_h as i32) - (self.font.cheight as i32)) / 2;
            let pad_x = bar_x + (10.0 * scale) as i32;
            let left_color = if self.prompt != PromptMode::None {
                theme.bar_accent
            } else {
                theme.bar_fg
            };
            self.font
                .draw_text(pixels, pw, ph, (pad_x, text_y), &left_text, left_color);
            if csd_layout.is_none() {
                let right_w = (right_text.chars().count() * self.font.cwidth) as i32;
                let right_x =
                    (pw as i32 - csd_border as i32 - right_w - (10.0 * scale) as i32).max(pad_x);
                self.font.draw_text(
                    pixels,
                    pw,
                    ph,
                    (right_x, text_y),
                    &right_text,
                    theme.bar_muted,
                );
            }
        }

        // Draw CSD titlebar & 4-sided outer border.
        if let Some(layout) = &csd_layout {
            let style = CsdStyle {
                titlebar_h: csd_h,
                border_w: csd_border,
                btn_w: csd_h,
                title_px: (self.ui.titlebar_font_px as f64 * scale) as f32,
                layout,
                right_info: &titlebar_info,
                bg: theme.bg,
                fg: theme.fg,
                activated: self.activated,
                maximized: self.maximized,
                menu_open: self.menu_open,
                hovered: self.hovered_btn,
                pressed: self.pressed_btn,
            };
            draw_csd(pixels, pw, ph, &self.font, &fname, &style);
        }

        // Draw hamburger menu overlay on top of everything (matching vex).
        if let Some(layout) = &menu_layout {
            let view = MenuView {
                zoom_pct,
                fit_label,
                page: self.page,
                page_count: self.doc.page_count,
                invert: self.invert,
                reloaded: self.menu_reloaded,
                bg: theme.bg,
                fg: theme.fg,
                hovered: self.menu_hovered,
            };
            draw_menu(pixels, pw, ph, &self.font, layout, &view);
        }

        if let Some(vp) = &self.viewport {
            vp.set_destination(self.logical_w.max(1), self.logical_h.max(1));
        } else if surface.version() >= 3 {
            surface.set_buffer_scale((self.scale_120 / 120).max(1) as i32);
        }

        let wl_buf = self.buffers[slot_idx].wl_buf.as_ref().unwrap();
        self.buffers[slot_idx].busy = true;
        surface.attach(Some(wl_buf), 0, 0);
        if surface.version() >= 4 {
            surface.damage_buffer(0, 0, pw as i32, ph as i32);
        } else {
            surface.damage(0, 0, self.logical_w, self.logical_h);
        }
        surface.frame(qh, ());
        surface.commit();

        self.frame_pending = true;
        self.dirty = false;
    }
}

pub fn run(cfg: ViewerConfig) -> Result<(), String> {
    let conn =
        Connection::connect_to_env().map_err(|e| format!("Wayland connection failed: {e}"))?;
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut app = App::new(cfg)?;

    let display = conn.display();
    display.get_registry(&qh, ());
    event_queue
        .roundtrip(&mut app)
        .map_err(|e| format!("Wayland roundtrip failed: {e}"))?;

    let compositor = app
        .compositor
        .clone()
        .ok_or("Compositor missing wl_compositor")?;
    let wm_base = app
        .wm_base
        .clone()
        .ok_or("Compositor missing xdg_wm_base")?;

    let surface = compositor.create_surface(&qh, ());
    if let Some(vp_mgr) = &app.viewporter {
        app.viewport = Some(vp_mgr.get_viewport(&surface, &qh, ()));
    }
    if let Some(fs_mgr) = &app.fractional_scale_mgr {
        let _ = fs_mgr.get_fractional_scale(&surface, &qh, ());
    }

    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let xdg_toplevel = xdg_surface.get_toplevel(&qh, ());
    let title = app
        .doc
        .path
        .file_name()
        .map(|n| format!("vue — {}", n.to_string_lossy()))
        .unwrap_or_else(|| "vue".into());
    xdg_toplevel.set_title(title);
    xdg_toplevel.set_app_id("vue".into());

    if let Some(dec_mgr) = &app.decoration_mgr {
        let dec = dec_mgr.get_toplevel_decoration(&xdg_toplevel, &qh, ());
        dec.unset_mode();
        app.decoration = Some(dec);
    } else {
        app.use_csd = true;
    }

    if let (Some(dm), Some(seat)) = (&app.data_device_mgr, &app.seat) {
        app.data_device = Some(dm.get_data_device(seat, &qh, ()));
    }
    if let (Some(pm), Some(seat)) = (&app.ps_device_mgr, &app.seat) {
        app.ps_device = Some(pm.get_device(seat, &qh, ()));
    }

    surface.commit();
    app.surface = Some(surface);
    app.xdg_surface = Some(xdg_surface);
    app.xdg_toplevel = Some(xdg_toplevel);

    let wl_fd = conn.as_fd().as_raw_fd();
    let ipc_fd = app.ipc.as_ref().map(|s| s.raw_fd());

    while !app.closed {
        event_queue
            .dispatch_pending(&mut app)
            .map_err(|e| format!("Wayland dispatch failed: {e}"))?;

        app.poll_ipc();

        if app.doc.poll_completed() {
            app.dirty = true;
        }
        if app.doc.check_file_changed(false) {
            app.after_reload();
        }

        let waiting_resize = if let Some(t) = app.resize_settled_at {
            if t.elapsed().as_millis() >= RESIZE_DEBOUNCE_MS {
                app.resize_settled_at = None;
                app.doc.cancel_pending_renders();
                app.request_current_and_neighbors();
                app.dirty = true;
                false
            } else {
                true
            }
        } else {
            false
        };

        let fading_scroll = app
            .last_scroll
            .is_some_and(|t| t.elapsed().as_millis() >= SCROLL_HOLD_MS);
        if fading_scroll {
            app.dirty = true;
            if app.last_scroll.unwrap().elapsed().as_millis() >= SCROLL_END_MS {
                app.last_scroll = None;
            }
        }
        let animating_hl = if let Some(hl) = &app.highlight {
            if hl.started.elapsed().as_millis() < HIGHLIGHT_MS {
                app.dirty = true;
                true
            } else {
                app.highlight = None;
                app.dirty = true;
                false
            }
        } else {
            false
        };

        if app
            .status_msg
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() >= Duration::from_secs(4))
        {
            app.status_msg = None;
            app.dirty = true;
        }
        app.draw_if_needed(&qh);
        let _ = conn.flush();

        let mut timeout_ms = if fading_scroll || animating_hl || waiting_resize {
            16
        } else {
            80
        };
        if app.repeat.timeout_ms >= 0 {
            timeout_ms = timeout_ms.min(app.repeat.timeout_ms);
        }

        if let Some(guard) = conn.prepare_read() {
            let mut fds = [
                libc::pollfd {
                    fd: wl_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: ipc_fd.unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds = if ipc_fd.is_some() { 2 } else { 1 };
            let ret = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout_ms) };
            if ret > 0 && (fds[0].revents & libc::POLLHUP) != 0 {
                app.closed = true;
                drop(guard);
            } else if ret > 0 && (fds[0].revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }
        }

        app.handle_repeat(&qh);
    }

    Ok(())
}

// --- Wayland Dispatch implementations ---

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
delegate_noop!(App: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: ignore wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore wl_data_offer::WlDataOffer);
delegate_noop!(App: ignore zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(App: ignore zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1);

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        app: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    app.compositor = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "wl_shm" => {
                    app.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    app.wm_base = Some(reg.bind(name, version.min(5), qh, ()));
                }
                "wl_seat" => {
                    app.seat = Some(reg.bind(name, version.min(7), qh, ()));
                }
                "wp_viewporter" => {
                    app.viewporter = Some(reg.bind(name, 1, qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    app.fractional_scale_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "zxdg_decoration_manager_v1" => {
                    app.decoration_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wp_cursor_shape_manager_v1" => {
                    app.cursor_shape_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_data_device_manager" => {
                    app.data_device_mgr = Some(reg.bind(name, version.min(3), qh, ()));
                }
                "zwp_primary_selection_device_manager_v1" => {
                    app.ps_device_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        app: &mut Self,
        xs: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
            let (new_w, new_h) = if app.pending_w > 0 && app.pending_h > 0 {
                (app.pending_w, app.pending_h)
            } else if !app.configured && app.bounds_w > 0 && app.bounds_h > 0 {
                let sz = app.doc.page_size(1);
                let aspect = (sz.width_pt / sz.height_pt.max(1.0)).clamp(0.5, 2.0);
                let max_w = (app.bounds_w * 85 / 100).max(320);
                let max_h = (app.bounds_h * 88 / 100).max(320);
                let desired_h = max_h;
                let desired_w = if aspect > 1.0 {
                    ((desired_h as f64) * aspect + 48.0).round() as i32
                } else {
                    let by_aspect = ((desired_h as f64) * aspect + 48.0).round() as i32;
                    let target_w = app.bounds_w * 60 / 100;
                    by_aspect.max(target_w)
                };
                (desired_w.clamp(320, max_w), desired_h)
            } else {
                (app.logical_w, app.logical_h)
            };

            if new_w != app.logical_w || new_h != app.logical_h {
                let (_, old_total_h, _) = app.doc_layout();
                let old_ratio = if old_total_h > 0 {
                    (app.scroll_y * app.scale_f()) / (old_total_h as f64)
                } else {
                    0.0
                };
                app.logical_w = new_w;
                app.logical_h = new_h;
                let (_, new_total_h, _) = app.doc_layout();
                app.scroll_y = (old_ratio * (new_total_h as f64)) / app.scale_f();
                if app.configured {
                    app.resize_settled_at = Some(Instant::now());
                }
            }

            let was_configured = app.configured;
            app.configured = true;
            app.clamp_scroll();
            if !was_configured {
                app.request_current_and_neighbors();
            }
            app.dirty = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                app.pending_w = width;
                app.pending_h = height;

                let mut new_max = false;
                let mut new_fs = false;
                let mut new_act = false;
                for c in states.as_chunks::<4>().0 {
                    let s = u32::from_ne_bytes(*c);
                    if s == xdg_toplevel::State::Maximized as u32 {
                        new_max = true;
                    } else if s == xdg_toplevel::State::Fullscreen as u32 {
                        new_fs = true;
                    } else if s == xdg_toplevel::State::Activated as u32 {
                        new_act = true;
                    }
                }
                if app.maximized != new_max || app.fullscreen != new_fs || app.activated != new_act
                {
                    app.maximized = new_max;
                    app.fullscreen = new_fs;
                    app.activated = new_act;
                    app.dirty = true;
                }
            }
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                if width > 0 && height > 0 {
                    app.bounds_w = width;
                    app.bounds_h = height;
                }
            }
            xdg_toplevel::Event::Close => {
                app.closed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            app.use_csd = matches!(
                mode,
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ClientSide)
            );
            app.dirty = true;
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale >= 60
            && scale != app.scale_120
        {
            app.scale_120 = scale;
            app.request_current_and_neighbors();
            app.dirty = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for App {
    fn event(
        app: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            app.buffers[slot].busy = false;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            app.frame_pending = false;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        app: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event
            && let WEnum::Value(caps) = capabilities
        {
            if caps.contains(wl_seat::Capability::Keyboard) && app.keyboard.is_none() {
                app.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !caps.contains(wl_seat::Capability::Keyboard)
                && let Some(kbd) = app.keyboard.take()
            {
                app.reset_repeat();
                if kbd.version() >= 3 {
                    kbd.release();
                }
            }
            if caps.contains(wl_seat::Capability::Pointer) && app.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                if let Some(mgr) = &app.cursor_shape_mgr {
                    app.cursor_shape_dev = Some(mgr.get_pointer(&ptr, qh, ()));
                }
                app.pointer = Some(ptr);
            } else if !caps.contains(wl_seat::Capability::Pointer)
                && let Some(ptr) = app.pointer.take()
            {
                if let Some(dev) = app.cursor_shape_dev.take() {
                    dev.destroy();
                }
                if ptr.version() >= 3 {
                    ptr.release();
                }
                app.current_cursor = None;
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if matches!(format, WEnum::Value(wl_keyboard::KeymapFormat::XkbV1)) {
                    app.xkb.load_keymap_from_fd(fd.as_raw_fd(), size as usize);
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                app.reset_repeat();
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                app.xkb
                    .update_modifiers(mods_depressed, mods_latched, mods_locked, group);
                app.reset_repeat();
            }
            wl_keyboard::Event::Key {
                serial, key, state, ..
            } => {
                if matches!(state, WEnum::Value(wl_keyboard::KeyState::Released)) {
                    if app.repeat.key == key {
                        app.reset_repeat();
                    }
                    return;
                }
                app.last_input_serial = serial;
                let sym = app.xkb.key_sym(key);
                if sym != KEY_NO_SYMBOL {
                    let ch = keysym_to_char(sym);
                    let mods = app.xkb.mods;
                    app.handle_key(sym, mods, ch, qh);
                    if app.xkb.key_repeats(key) && app.repeat.delay_ms >= 0 {
                        app.repeat.key = key;
                        app.repeat.sym = sym;
                        app.repeat.ch = ch;
                        app.repeat.timeout_ms = app.repeat.delay_ms;
                        app.repeat.last_tick = Instant::now();
                    }
                }
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                let rate = rate.min(1000);
                app.repeat.interval_ms = if rate > 0 { 1000 / rate } else { -1 };
                app.repeat.delay_ms = if rate > 0 { delay } else { -1 };
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                app.pointer_serial = serial;
                app.pointer_x = surface_x;
                app.pointer_y = surface_y;
                app.current_cursor = None;
                if app.update_scroll_hover().is_some() {
                    app.set_cursor_shape(CursorShape::Pointer);
                    return;
                }
                let zone = app.hit_test(surface_x, surface_y);
                let hov = match zone {
                    HitZone::Button(b) => Some(b),
                    _ => None,
                };
                if app.hovered_btn != hov {
                    app.hovered_btn = hov;
                    app.dirty = true;
                }
                let shape =
                    if zone == HitZone::Client && app.is_over_cached_word(surface_x, surface_y) {
                        CursorShape::Text
                    } else {
                        Self::cursor_for_zone(zone)
                    };
                app.set_cursor_shape(shape);
            }
            wl_pointer::Event::Leave { .. } => {
                app.pressed_link = None;
                app.current_cursor = None;
                if app.scroll_grab.take().is_some() || app.scroll_hover {
                    app.scroll_hover = false;
                    app.last_scroll = Some(Instant::now());
                    app.dirty = true;
                }
                app.axis_source = None;
                app.pending_axis_x = 0.0;
                app.pending_axis_y = 0.0;
                if app.hovered_btn.take().is_some()
                    || app.pressed_btn.take().is_some()
                    || app.menu_hovered.take().is_some()
                    || app.hovered_link.take().is_some()
                {
                    app.dirty = true;
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                app.pointer_x = surface_x;
                app.pointer_y = surface_y;
                if let Some(grab) = app.scroll_grab {
                    if let Some(bar) = app.scrollbar(app.doc_layout().1) {
                        let target = bar.target(app.scroll_pointer_y(), grab);
                        app.scroll_by(0.0, target - app.scroll_y);
                    }
                    return;
                }
                if !app.selecting && !app.dragging && app.update_scroll_hover().is_some() {
                    app.set_cursor_shape(CursorShape::Pointer);
                    return;
                }
                if let Some(layout) = app.menu_layout() {
                    let px = surface_x * app.scale_f();
                    let py = surface_y * app.scale_f();
                    if layout.panel.contains(px, py) {
                        let new_hover = layout.hit_test(px, py);
                        if app.menu_hovered != new_hover {
                            app.menu_hovered = new_hover;
                            app.dirty = true;
                        }
                        if app.hovered_btn.take().is_some() {
                            app.dirty = true;
                        }
                        app.set_cursor_shape(CursorShape::Default);
                        return;
                    } else if app.menu_hovered.take().is_some() {
                        app.dirty = true;
                    }
                }
                if app
                    .pressed_link
                    .as_ref()
                    .is_some_and(|(_, x, y)| (surface_x - x).hypot(surface_y - y) >= 5.0)
                {
                    app.pressed_link = None;
                }
                if app.selecting {
                    if app.pressed_link.is_none() {
                        if let Some((anchor_page, anchor_idx)) = app.sel_anchor
                            && let Some((hit_page, hit_idx)) =
                                app.hit_test_word(surface_x, surface_y, false)
                            && hit_page == anchor_page
                        {
                            app.sel_dragged = true;
                            let next = TextSelection {
                                page: anchor_page,
                                anchor: anchor_idx,
                                focus: hit_idx,
                            };
                            if app.selection != Some(next) {
                                app.selection = Some(next);
                                app.dirty = true;
                            }
                        }
                        app.set_cursor_shape(CursorShape::Text);
                    }
                } else if app.dragging {
                    let dx = app.drag_last_x - surface_x;
                    let dy = app.drag_last_y - surface_y;
                    app.drag_last_x = surface_x;
                    app.drag_last_y = surface_y;
                    app.scroll_by(dx, dy);
                    app.set_cursor_shape(CursorShape::Grabbing);
                } else {
                    let zone = app.hit_test(surface_x, surface_y);
                    let hov = match zone {
                        HitZone::Button(b) => Some(b),
                        _ => None,
                    };
                    if app.hovered_btn != hov {
                        app.hovered_btn = hov;
                        app.dirty = true;
                    }
                    let hovered_link = if zone == HitZone::Client {
                        app.hit_test_link(surface_x, surface_y)
                    } else {
                        None
                    };
                    if app.hovered_link != hovered_link {
                        app.hovered_link = hovered_link;
                        app.dirty = true;
                    }
                    let shape = if app.hovered_link.is_some() {
                        CursorShape::Pointer
                    } else if zone == HitZone::Client
                        && app.is_over_cached_word(surface_x, surface_y)
                    {
                        CursorShape::Text
                    } else {
                        Self::cursor_for_zone(zone)
                    };
                    app.set_cursor_shape(shape);
                }
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state,
                ..
            } => {
                const BTN_LEFT: u32 = 0x110;
                const BTN_MIDDLE: u32 = 0x112;
                const BTN_SIDE: u32 = 0x113;
                const BTN_EXTRA: u32 = 0x114;
                let pressed = matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                if pressed {
                    app.last_input_serial = serial;
                }
                if button == BTN_SIDE {
                    if pressed {
                        app.jump_history_back();
                    }
                    return;
                }
                if button == BTN_EXTRA {
                    if pressed {
                        app.jump_history_forward();
                    }
                    return;
                }
                if button == BTN_MIDDLE {
                    if pressed {
                        app.dragging = true;
                        app.drag_last_x = app.pointer_x;
                        app.drag_last_y = app.pointer_y;
                        app.set_cursor_shape(CursorShape::Grabbing);
                    } else {
                        app.dragging = false;
                        app.set_cursor_shape(CursorShape::Default);
                    }
                    return;
                }
                if button == BTN_LEFT {
                    if !pressed && app.scroll_grab.take().is_some() {
                        app.last_scroll = Some(Instant::now());
                        app.dirty = true;
                        let shape = if app.update_scroll_hover().is_some() {
                            CursorShape::Pointer
                        } else {
                            CursorShape::Default
                        };
                        app.set_cursor_shape(shape);
                        return;
                    }
                    if pressed && let Some(bar) = app.update_scroll_hover() {
                        let y = app.scroll_pointer_y();
                        let grab = bar.grab(y);
                        app.scroll_grab = Some(grab);
                        app.set_cursor_shape(CursorShape::Grabbing);
                        if y < bar.top as f64 || y > (bar.top + bar.height) as f64 {
                            app.scroll_by(0.0, bar.target(y, grab) - app.scroll_y);
                        }
                        return;
                    }
                    let zone = app.hit_test(app.pointer_x, app.pointer_y);
                    if let Some(layout) = app.menu_layout() {
                        let px = app.pointer_x * app.scale_f();
                        let py = app.pointer_y * app.scale_f();
                        if layout.panel.contains(px, py) {
                            if pressed && let Some(act) = layout.hit_test(px, py) {
                                app.apply_menu_action(act);
                            }
                            return;
                        } else if pressed && zone != HitZone::Button(CsdButton::Menu) {
                            app.close_menu();
                            if zone == HitZone::Client {
                                return;
                            }
                        }
                    }
                    if pressed {
                        match zone {
                            HitZone::Resize(edge) => {
                                if let (Some(tl), Some(seat)) = (&app.xdg_toplevel, &app.seat) {
                                    tl.resize(seat, serial, edge);
                                }
                                return;
                            }
                            HitZone::Button(btn) => {
                                app.pressed_btn = Some(btn);
                                app.dirty = true;
                                return;
                            }
                            HitZone::Titlebar => {
                                if let (Some(tl), Some(seat)) = (&app.xdg_toplevel, &app.seat) {
                                    let now = Instant::now();
                                    let is_dbl = app.last_titlebar_click.is_some_and(|t| {
                                        now.duration_since(t).as_millis() < DOUBLE_CLICK_MS
                                    });
                                    if is_dbl {
                                        app.last_titlebar_click = None;
                                        if app.maximized {
                                            tl.unset_maximized();
                                        } else {
                                            tl.set_maximized();
                                        }
                                    } else {
                                        app.last_titlebar_click = Some(now);
                                        tl._move(seat, serial);
                                    }
                                }
                                return;
                            }
                            HitZone::Client => {}
                        }
                        let (px, py) = (app.pointer_x, app.pointer_y);
                        app.pressed_link = app
                            .hit_test_link(px, py)
                            .filter(|target| link_enabled(target, app.xkb.mods))
                            .map(|target| (target, px, py));
                        if app.xkb.mods == MOD_CTRL && app.pressed_link.is_none() {
                            app.handle_inverse_click(px, py);
                        } else {
                            if let Some((page, word_idx)) = app.hit_test_word(px, py, true) {
                                let now = Instant::now();
                                let is_dbl = app.pressed_link.is_none()
                                    && app.last_text_click.is_some_and(|(t, p, idx)| {
                                        p == page
                                            && idx == word_idx
                                            && now.duration_since(t).as_millis() < DOUBLE_CLICK_MS
                                    });
                                if is_dbl {
                                    app.last_text_click = None;
                                    app.selecting = false;
                                    app.sel_dragged = false;
                                    app.sel_anchor = None;
                                    app.selection = Some(TextSelection {
                                        page,
                                        anchor: word_idx,
                                        focus: word_idx,
                                    });
                                    if let Some(txt) = app.selected_text() {
                                        app.ps_copy_text(txt, serial, qh);
                                    }
                                    app.dirty = true;
                                } else {
                                    app.last_text_click = Some((now, page, word_idx));
                                    app.selecting = true;
                                    app.sel_dragged = false;
                                    app.sel_anchor = Some((page, word_idx));
                                    if app.selection.take().is_some() {
                                        app.dirty = true;
                                    }
                                }
                            } else {
                                if app.selection.take().is_some() {
                                    app.dirty = true;
                                }
                                if app.pressed_link.is_none() {
                                    app.dragging = true;
                                    app.drag_last_x = px;
                                    app.drag_last_y = py;
                                    app.set_cursor_shape(CursorShape::Grabbing);
                                }
                            }
                        }
                    } else {
                        if let Some(btn) = app.pressed_btn.take() {
                            app.dirty = true;
                            if zone == HitZone::Button(btn) {
                                match btn {
                                    CsdButton::Menu => app.toggle_menu(),
                                    CsdButton::Minimize => {
                                        if let Some(tl) = &app.xdg_toplevel {
                                            tl.set_minimized();
                                        }
                                    }
                                    CsdButton::Maximize => {
                                        if let Some(tl) = &app.xdg_toplevel {
                                            if app.maximized {
                                                tl.unset_maximized();
                                            } else {
                                                tl.set_maximized();
                                            }
                                        }
                                    }
                                    CsdButton::Close => {
                                        app.closed = true;
                                    }
                                }
                            }
                        }
                        let was_sel_dragged = app.sel_dragged;
                        if app.selecting {
                            app.selecting = false;
                            app.sel_anchor = None;
                            if app.sel_dragged
                                && let Some(txt) = app.selected_text()
                            {
                                app.ps_copy_text(txt, serial, qh);
                            }
                            app.sel_dragged = false;
                        }
                        if let Some((target, press_x, press_y)) = app.pressed_link.take() {
                            let dist = (app.pointer_x - press_x).hypot(app.pointer_y - press_y);
                            if !was_sel_dragged
                                && dist < 5.0
                                && zone == HitZone::Client
                                && link_enabled(&target, app.xkb.mods)
                                && app.hit_test_link(app.pointer_x, app.pointer_y).as_ref()
                                    == Some(&target)
                            {
                                app.last_text_click = None;
                                app.open_link(target);
                            }
                        }
                        if app.dragging {
                            app.dragging = false;
                            app.set_cursor_shape(CursorShape::Default);
                        }
                    }
                }
            }
            wl_pointer::Event::AxisSource {
                axis_source: WEnum::Value(src),
            } => {
                app.axis_source = Some(src);
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                if matches!(axis, WEnum::Value(wl_pointer::Axis::VerticalScroll)) {
                    app.pending_axis_y += value;
                } else if matches!(axis, WEnum::Value(wl_pointer::Axis::HorizontalScroll)) {
                    app.pending_axis_x += value;
                }
            }
            wl_pointer::Event::Frame => {
                let dx = std::mem::take(&mut app.pending_axis_x);
                let dy = std::mem::take(&mut app.pending_axis_y);
                let src = app.axis_source.take();
                if dx != 0.0 || dy != 0.0 {
                    let is_touchpad = matches!(
                        src,
                        Some(wl_pointer::AxisSource::Finger | wl_pointer::AxisSource::Continuous)
                    );
                    let mult = if is_touchpad { 1.0 } else { 3.5 };
                    if dy != 0.0 && (app.xkb.mods & MOD_CTRL) != 0 {
                        if is_touchpad {
                            let factor = (-dy * 0.008).exp().clamp(0.85, 1.18);
                            app.zoom_by(factor);
                        } else if dy < 0.0 {
                            app.zoom_by(1.12);
                        } else {
                            app.zoom_by(1.0 / 1.12);
                        }
                    } else if dy != 0.0 && (app.xkb.mods & MOD_SHIFT) != 0 {
                        app.scroll_by((dx + dy) * mult, 0.0);
                    } else {
                        app.scroll_by(dx * mult, dy * mult);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::DataOffer { id } = event {
            id.destroy();
        }
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        app: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if app.data_source.as_ref() != Some(source) {
            return;
        }
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let text = app.copy_data.clone();
                std::thread::spawn(move || {
                    let _ = std::fs::File::from(fd).write_all(text.as_bytes());
                });
            }
            wl_data_source::Event::Cancelled => {
                app.d_uncopy();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_device_v1::Event::DataOffer { offer } = event {
            offer.destroy();
        }
    }

    event_created_child!(App, zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1, ()> for App {
    fn event(
        app: &mut Self,
        source: &zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if app.ps_source.as_ref() != Some(source) {
            return;
        }
        match event {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => {
                let text = app.ps_copy_data.clone();
                std::thread::spawn(move || {
                    let _ = std::fs::File::from(fd).write_all(text.as_bytes());
                });
            }
            zwp_primary_selection_source_v1::Event::Cancelled => {
                app.ps_uncopy();
            }
            _ => {}
        }
    }
}

#[test]
fn scroll_thumb_tracks_viewport() {
    assert_eq!(scroll_thumb(600, 600, 0.0, 1.0), None);
    assert_eq!(scroll_thumb(600, 1800, 0.0, 1.0), Some((0, 200)));
    assert_eq!(scroll_thumb(600, 1800, 300.0, 2.0), Some((200, 200)));
    assert_eq!(scroll_thumb(600, 60000, 29700.0, 2.0), Some((552, 48)));
}

#[test]
fn scrollbar_drag_follows_pointer() {
    let bar = Scrollbar {
        top: 200,
        height: 200,
        travel: 400.0,
        max_scroll: 600.0,
    };
    let grab = bar.grab(225.0);
    assert_eq!(bar.target(225.0, grab), 300.0);
    assert_eq!(bar.target(125.0, grab), 150.0);
    assert_eq!(bar.target(325.0, grab), 450.0);
    assert_eq!(bar.target(-20.0, grab), 0.0);
    assert_eq!(bar.target(700.0, grab), 600.0);
    assert_eq!(bar.grab(500.0), 0.5);
    for scale in [1.0, 1.25, 2.0] {
        let (top, height) = scroll_thumb(600, 60000, 0.0, scale).unwrap();
        let travel = 600.0 - height as f64;
        let bar = Scrollbar {
            top,
            height,
            travel,
            max_scroll: 59400.0 / scale,
        };
        let grab = bar.grab(5.0 * scale);
        let target = bar.target(5.0 * scale + travel / 2.0, grab);
        assert_eq!(
            scroll_thumb(600, 60000, target, scale),
            Some(((travel / 2.0).round() as i32, height))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_external_links_require_ctrl() {
        for link in [
            LinkTarget::Uri("https://example.org".into()),
            LinkTarget::RemoteFile {
                path: "other.pdf".into(),
                page: None,
            },
        ] {
            assert!(!link_enabled(&link, 0));
            assert!(link_enabled(&link, MOD_CTRL));
            assert!(!link_enabled(&link, MOD_SHIFT));
        }
        let page = LinkTarget::GotoPage {
            page: 2,
            y_pt: None,
        };
        assert!(link_enabled(&page, 0));
        assert!(!link_enabled(&page, MOD_CTRL));
    }
}
