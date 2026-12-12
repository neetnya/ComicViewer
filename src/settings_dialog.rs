use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::{w, Interface};
use windows::Win32::Foundation::{
    BOOL, DXGI_STATUS_OCCLUDED, FALSE, HINSTANCE, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
    D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISurface, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_BACK, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, GetWindowRect, LoadCursorW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, CS_HREDRAW,
    CS_VREDRAW, GWLP_USERDATA, HMENU, IDC_ARROW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG,
    SWP_NOOWNERZORDER, SWP_NOZORDER, SW_SHOW, WINDOW_EX_STYLE, WM_CAPTURECHANGED, WM_CHAR,
    WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSEXW,
    WS_CAPTION, WS_POPUP, WS_SYSMENU,
};

use crate::config::{AppConfig, ImageFitMode};
use crate::file_assoc;
use crate::renderer::{mat_identity, RectF};
use crate::win32_helpers::{d2d_color_from_hex, d2d_rgba, load_app_icons, show_message_box};

const DLG_DIP_W: f32 = 556.0;
const DLG_DIP_H: f32 = 670.0;
const FOOTER_H: f32 = 58.0;

const BG_PRESETS: &[(&str, &str)] = &[
    ("深灰", "#1a1a1a"),
    ("纯黑", "#000000"),
    ("护眼绿", "#1a221c"),
    ("深蓝灰", "#1b1f26"),
    ("浅灰", "#e8e8e8"),
];

const FIT_PRESETS: &[(&str, ImageFitMode)] = &[
    ("适应窗口", ImageFitMode::FitWindow),
    ("适应宽度", ImageFitMode::FitWidth),
    ("1:1 原图", ImageFitMode::ActualSize),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldId {
    PageGap,
    ScrollStep,
    AutoSpeed,
    PreloadUp,
    PreloadDown,
}

impl FieldId {
    fn next(self) -> Self {
        match self {
            Self::PageGap => Self::ScrollStep,
            Self::ScrollStep => Self::AutoSpeed,
            Self::AutoSpeed => Self::PreloadUp,
            Self::PreloadUp => Self::PreloadDown,
            Self::PreloadDown => Self::PageGap,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::PageGap => Self::PreloadDown,
            Self::ScrollStep => Self::PageGap,
            Self::AutoSpeed => Self::ScrollStep,
            Self::PreloadUp => Self::AutoSpeed,
            Self::PreloadDown => Self::PreloadUp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    None,
    WidthSlider,
    Field(FieldId),
    StepMinus(FieldId),
    StepPlus(FieldId),
    BgSwatch(usize),
    FitSeg(usize),
    ToggleDual,
    ToggleRtl,
    ToggleFullscreen,
    ToggleTruncate,
    ToggleConfirmDel,
    BtnAssoc,
    BtnUnassoc,
    BtnSave,
    BtnCancel,
}

struct HitRect {
    rect: RectF,
    target: HitTarget,
    in_footer: bool,
}

enum DeferredDlgAction {
    None,
    CloseSave,
    CloseCancel,
    RegisterAssoc,
    UnregisterAssoc,
}

struct SettingsGpu {
    _d3d_device: ID3D11Device,
    _d2d_device: ID2D1Device,
    ctx: ID2D1DeviceContext,
    swap_chain: IDXGISwapChain1,
    _dwrite: IDWriteFactory,
    fmt_title: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_label: IDWriteTextFormat,
    fmt_label_center: IDWriteTextFormat,
    fmt_hint: IDWriteTextFormat,
    fmt_wrap: IDWriteTextFormat,
    brush: ID2D1SolidColorBrush,
}

struct SettingsGfx {
    hwnd: HWND,
    gpu: Option<SettingsGpu>,
    dpi: f32,
    phys_w: u32,
    phys_h: u32,
}

impl SettingsGfx {
    fn new(
        hwnd: HWND,
        phys_w: u32,
        phys_h: u32,
        dpi: f32,
        shared: Option<(ID3D11Device, ID2D1Device, IDWriteFactory)>,
    ) -> windows::core::Result<Self> {
        let mut gfx = Self {
            hwnd,
            gpu: None,
            dpi: dpi.max(96.0),
            phys_w: phys_w.max(1),
            phys_h: phys_h.max(1),
        };
        gfx.init_gpu(shared)?;
        Ok(gfx)
    }

    fn init_gpu(
        &mut self,
        shared: Option<(ID3D11Device, ID2D1Device, IDWriteFactory)>,
    ) -> windows::core::Result<()> {
        unsafe {
            let (d3d_device, d2d_device, dwrite) = if let Some(s) = shared {
                s
            } else {
                let levels = [
                    D3D_FEATURE_LEVEL_11_1,
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                    D3D_FEATURE_LEVEL_10_0,
                ];
                let mut d3d_dev = None;
                let mut d3d_ctx = None;
                let hw = D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_dev),
                    None,
                    Some(&mut d3d_ctx),
                );
                if hw.is_err() {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_WARP,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut d3d_dev),
                        None,
                        Some(&mut d3d_ctx),
                    )?;
                }
                let d3d_dev = d3d_dev.unwrap();
                let dxgi_dev: IDXGIDevice = d3d_dev.cast()?;
                let d2d_factory: ID2D1Factory1 =
                    D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
                let d2d_dev = d2d_factory.CreateDevice(&dxgi_dev)?;
                let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                (d3d_dev, d2d_dev, dwrite)
            };

            let dxgi_dev: IDXGIDevice = d3d_device.cast()?;
            let adapter = dxgi_dev.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;

            let ctx = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: self.phys_w.max(1),
                Height: self.phys_h.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: FALSE,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let swap_chain =
                factory.CreateSwapChainForHwnd(&d3d_device, self.hwnd, &desc, None, None)?;
            let _ = factory.MakeWindowAssociation(self.hwnd, DXGI_MWA_NO_ALT_ENTER);

            let fmt_title = make_fmt(
                &dwrite,
                16.0,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_section = make_fmt(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_label = make_fmt(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_label_center = make_fmt(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_hint = make_fmt(
                &dwrite,
                11.5,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_wrap = make_fmt(
                &dwrite,
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                true,
            )?;

            let brush = ctx.CreateSolidColorBrush(&d2d_rgba(255, 255, 255, 255), None)?;

            self.gpu = Some(SettingsGpu {
                _d3d_device: d3d_device,
                _d2d_device: d2d_device,
                ctx,
                swap_chain,
                _dwrite: dwrite,
                fmt_title,
                fmt_section,
                fmt_label,
                fmt_label_center,
                fmt_hint,
                fmt_wrap,
                brush,
            });
            self.bind_target()?;
            Ok(())
        }
    }

    fn recreate_if_lost(&mut self) {
        if let Some(old) = self.gpu.take() {
            unsafe {
                old.ctx.SetTarget(None);
            }
            drop(old);
        }
        let mut rc = RECT::default();
        unsafe {
            if GetClientRect(self.hwnd, &mut rc).is_ok() {
                let cw = (rc.right - rc.left).max(0) as u32;
                let ch = (rc.bottom - rc.top).max(0) as u32;
                if cw > 0 && ch > 0 {
                    self.phys_w = cw;
                    self.phys_h = ch;
                }
            }
        }
        let _ = self.init_gpu(None);
    }

    fn bind_target(&mut self) -> windows::core::Result<()> {
        let Some(ref g) = self.gpu else {
            return Ok(());
        };
        unsafe {
            let back: IDXGISurface = g.swap_chain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: self.dpi,
                dpiY: self.dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let target = g.ctx.CreateBitmapFromDxgiSurface(&back, Some(&props))?;
            g.ctx.SetTarget(&target);
            g.ctx.SetDpi(self.dpi, self.dpi);
            Ok(())
        }
    }

    fn set_dpi(&mut self, dpi: f32) {
        self.dpi = dpi.max(96.0);
        if let Some(ref g) = self.gpu {
            unsafe {
                g.ctx.SetDpi(self.dpi, self.dpi);
            }
        }
        let _ = self.bind_target();
    }

    fn resize(&mut self, phys_w: u32, phys_h: u32) {
        let w = phys_w.max(1);
        let h = phys_h.max(1);
        if w == self.phys_w && h == self.phys_h {
            return;
        }
        let Some(ref g) = self.gpu else {
            self.phys_w = w;
            self.phys_h = h;
            return;
        };
        unsafe {
            g.ctx.SetTarget(None);
            if g.swap_chain
                .ResizeBuffers(
                    0,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .is_ok()
            {
                self.phys_w = w;
                self.phys_h = h;
                let _ = self.bind_target();
            } else {
                self.phys_w = 0;
                self.phys_h = 0;
            }
        }
    }

    fn phys_size(&self) -> (u32, u32) {
        (self.phys_w, self.phys_h)
    }

    fn dpi_scale(&self) -> f32 {
        self.dpi / 96.0
    }

    fn dip_size(&self) -> (f32, f32) {
        let s = self.dpi_scale();
        (self.phys_w.max(1) as f32 / s, self.phys_h.max(1) as f32 / s)
    }
}

fn fill_rect_s(g: &SettingsGpu, r: RectF, c: D2D1_COLOR_F) {
    unsafe {
        g.brush.SetColor(&c);
        let dr = r.to_d2d();
        g.ctx.FillRectangle(&dr, &g.brush);
    }
}

fn fill_rr_s(g: &SettingsGpu, r: RectF, rad: f32, c: D2D1_COLOR_F) {
    unsafe {
        g.brush.SetColor(&c);
        let rr = D2D1_ROUNDED_RECT {
            rect: r.to_d2d(),
            radiusX: rad,
            radiusY: rad,
        };
        g.ctx.FillRoundedRectangle(&rr, &g.brush);
    }
}

fn stroke_rr_s(g: &SettingsGpu, r: RectF, rad: f32, c: D2D1_COLOR_F, w: f32) {
    unsafe {
        g.brush.SetColor(&c);
        let rr = D2D1_ROUNDED_RECT {
            rect: r.to_d2d(),
            radiusX: rad,
            radiusY: rad,
        };
        g.ctx.DrawRoundedRectangle(&rr, &g.brush, w, None);
    }
}

fn fill_circle_s(g: &SettingsGpu, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F) {
    unsafe {
        g.brush.SetColor(&c);
        let e = D2D1_ELLIPSE {
            point: D2D_POINT_2F { x: cx, y: cy },
            radiusX: r,
            radiusY: r,
        };
        g.ctx.FillEllipse(&e, &g.brush);
    }
}

fn draw_text_s(g: &SettingsGpu, text: &str, fmt: &IDWriteTextFormat, r: RectF, c: D2D1_COLOR_F) {
    if text.is_empty() {
        return;
    }
    let mut stack = [0u16; 128];
    let mut len = 0usize;
    let mut overflow = false;
    for u in text.encode_utf16() {
        if len < stack.len() {
            stack[len] = u;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    unsafe {
        g.brush.SetColor(&c);
        let dr = r.to_d2d();
        if !overflow {
            g.ctx.DrawText(
                &stack[..len],
                fmt,
                &dr,
                &g.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        } else {
            let wide: Vec<u16> = text.encode_utf16().collect();
            g.ctx.DrawText(
                &wide,
                fmt,
                &dr,
                &g.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

fn make_fmt(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    valign: windows::Win32::Graphics::DirectWrite::DWRITE_PARAGRAPH_ALIGNMENT,
    wrap: bool,
) -> windows::core::Result<IDWriteTextFormat> {
    unsafe {
        let fmt = dwrite.CreateTextFormat(
            w!("Microsoft YaHei UI"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-CN"),
        )?;
        fmt.SetTextAlignment(align)?;
        fmt.SetParagraphAlignment(valign)?;
        fmt.SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        })?;
        Ok(fmt)
    }
}

struct SettingsState {
    hwnd: HWND,
    owner: HWND,
    gfx: SettingsGfx,
    working: AppConfig,
    saved: bool,
    closed: bool,

    txt_gap: String,
    txt_scroll_step: String,
    txt_auto_speed: String,
    txt_preload_up: String,
    txt_preload_down: String,

    focused_field: Option<FieldId>,
    hovered: HitTarget,
    mouse_tracked: bool,
    last_mouse_dip: (f32, f32),
    dragging_slider: bool,
    slider_track_rect: RectF,
    scroll_y: f32,
    content_height: f32,
    hits: Vec<HitRect>,

    assoc_registered: bool,
    assoc_matches: bool,
    error_banner: Option<String>,
}

impl SettingsState {
    fn refresh_assoc(&mut self) {
        let (reg, matches) = file_assoc::get_registration_state();
        self.assoc_registered = reg;
        self.assoc_matches = matches;
    }

    fn field_text_mut(&mut self, id: FieldId) -> &mut String {
        match id {
            FieldId::PageGap => &mut self.txt_gap,
            FieldId::ScrollStep => &mut self.txt_scroll_step,
            FieldId::AutoSpeed => &mut self.txt_auto_speed,
            FieldId::PreloadUp => &mut self.txt_preload_up,
            FieldId::PreloadDown => &mut self.txt_preload_down,
        }
    }

    fn field_content_y(&self, id: FieldId) -> f32 {
        // 与布局坐标严格一致（未减 scroll_y 的正文 Y 坐标），用于聚焦自动滚动入视野
        match id {
            FieldId::PageGap => 16.0 + 36.0 + 12.0 + 26.0 + 26.0 + 32.0,
            FieldId::ScrollStep => 16.0 + 36.0 + 186.0 + 12.0 + 12.0 + 28.0,
            FieldId::AutoSpeed => 16.0 + 36.0 + 186.0 + 12.0 + 12.0 + 28.0 + 36.0,
            FieldId::PreloadUp | FieldId::PreloadDown => {
                16.0 + 36.0 + 186.0 + 12.0 + 12.0 + 28.0 + 72.0
            }
        }
    }

    fn ensure_field_visible(&mut self, id: FieldId) {
        let (_, h) = self.gfx.dip_size();
        let body_h = (h - FOOTER_H).max(100.0);
        let fy = self.field_content_y(id);
        let max_s = (self.content_height - body_h).max(0.0);
        if fy < self.scroll_y + 16.0 {
            self.scroll_y = (fy - 24.0).clamp(0.0, max_s);
        } else if fy + 40.0 > self.scroll_y + body_h {
            self.scroll_y = (fy + 48.0 - body_h).clamp(0.0, max_s);
        }
        self.rebuild_hits();
    }

    fn step_field(&mut self, id: FieldId, dir: i32) {
        let (min, max, delta) = match id {
            FieldId::PageGap => (0, 40, 2),
            FieldId::ScrollStep => (50, 5000, 50),
            FieldId::AutoSpeed => (20, 3000, 20),
            FieldId::PreloadUp => (0, 50, 1),
            FieldId::PreloadDown => (0, 50, 1),
        };
        let s = self.field_text_mut(id);
        let cur = s.trim().parse::<i32>().unwrap_or(min);
        let next = (cur + dir * delta).clamp(min, max);
        *s = next.to_string();
        self.error_banner = None;
    }

    fn update_slider_from_x(&mut self, x: f32) {
        let r = self.slider_track_rect;
        if r.width() <= 1.0 {
            return;
        }
        let ratio = ((x - r.left) / r.width()).clamp(0.0, 1.0);
        let raw_pct = 10.0 + ratio * 90.0;
        let snapped = ((raw_pct / 5.0).round() * 5.0).clamp(10.0, 100.0);
        self.working.comic_width_ratio = snapped as f64 / 100.0;
    }

    fn request_redraw(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn try_commit(&mut self) -> bool {
        let parse_f64 = |s: &str, min: f64, max: f64| -> Option<f64> {
            let v: f64 = s.trim().parse().ok()?;
            if v.is_finite() && v >= min && v <= max {
                Some(v)
            } else {
                None
            }
        };
        let parse_i32 = |s: &str, min: i32, max: i32| -> Option<i32> {
            let v: i32 = s.trim().parse().ok()?;
            if v >= min && v <= max {
                Some(v)
            } else {
                None
            }
        };

        let Some(gap) = parse_f64(&self.txt_gap, 0.0, 40.0) else {
            self.error_banner = Some("漫画页面间距需在 0 ~ 40 之间".to_string());
            self.focused_field = Some(FieldId::PageGap);
            self.ensure_field_visible(FieldId::PageGap);
            return false;
        };
        let Some(step) = parse_f64(&self.txt_scroll_step, 50.0, 5000.0) else {
            self.error_banner = Some("滚轮滚动步长需在 50 ~ 5000 之间".to_string());
            self.focused_field = Some(FieldId::ScrollStep);
            self.ensure_field_visible(FieldId::ScrollStep);
            return false;
        };
        let Some(auto_spd) = parse_f64(&self.txt_auto_speed, 20.0, 3000.0) else {
            self.error_banner = Some("自动滚动速度需在 20 ~ 3000 之间".to_string());
            self.focused_field = Some(FieldId::AutoSpeed);
            self.ensure_field_visible(FieldId::AutoSpeed);
            return false;
        };
        let Some(up) = parse_i32(&self.txt_preload_up, 0, 50) else {
            self.error_banner = Some("向上预加载页数需为 0 ~ 50 的整数".to_string());
            self.focused_field = Some(FieldId::PreloadUp);
            self.ensure_field_visible(FieldId::PreloadUp);
            return false;
        };
        let Some(down) = parse_i32(&self.txt_preload_down, 0, 50) else {
            self.error_banner = Some("向下预加载页数需为 0 ~ 50 的整数".to_string());
            self.focused_field = Some(FieldId::PreloadDown);
            self.ensure_field_visible(FieldId::PreloadDown);
            return false;
        };

        self.working.comic_page_gap = gap;
        self.working.scroll_step_pixels = step;
        self.working.auto_scroll_speed = auto_spd;
        self.working.preload_up_count = up;
        self.working.preload_down_count = down;
        self.working.sanitize();
        self.error_banner = None;
        true
    }

    /// 独立于 `paint()` 的命中区域构建，滚轮/窗口缩放后立刻重算，消除“快滚快点命中旧坐标”Bug。
    fn rebuild_hits(&mut self) {
        let (w, h) = self.gfx.dip_size();
        let body_h = (h - FOOTER_H).max(100.0);
        self.hits.clear();

        let pad_x = 18.0;
        let card_w = (w - pad_x * 2.0 - 6.0).max(280.0);
        let ix = pad_x + 16.0;
        let iw = card_w - 32.0;

        let mut y = 16.0 - self.scroll_y;
        let content_origin = -self.scroll_y; // 包含顶部 16px 边距，底部不再裁切

        y += 36.0;

        // 卡片 1：显示与外观
        let card1_h = 186.0;
        let mut cy = y + 12.0 + 26.0 + 26.0;
        let slider_hit = RectF::new(ix, cy, ix + iw, cy + 24.0);
        self.slider_track_rect = RectF::new(ix + 7.0, cy + 9.5, ix + iw - 7.0, cy + 14.5);
        self.hits.push(HitRect {
            rect: slider_hit,
            target: HitTarget::WidthSlider,
            in_footer: false,
        });
        cy += 32.0;
        push_stepper_hits(&mut self.hits, ix + 108.0, cy, FieldId::PageGap);
        cy += 36.0;

        let swatch_area_x = ix + 60.0;
        let swatch_gap = 6.0;
        let sw_w = ((iw - 60.0 - swatch_gap * 4.0) / 5.0).max(58.0);
        for idx in 0..BG_PRESETS.len() {
            let sx = swatch_area_x + idx as f32 * (sw_w + swatch_gap);
            self.hits.push(HitRect {
                rect: RectF::new(sx, cy, sx + sw_w, cy + 28.0),
                target: HitTarget::BgSwatch(idx),
                in_footer: false,
            });
        }
        y += card1_h + 12.0;

        // 卡片 2：滚动与预加载
        let card2_h = 152.0;
        let mut cy = y + 12.0 + 28.0;
        push_stepper_hits(&mut self.hits, ix + 108.0, cy, FieldId::ScrollStep);
        cy += 36.0;
        push_stepper_hits(&mut self.hits, ix + 108.0, cy, FieldId::AutoSpeed);
        cy += 36.0;
        push_stepper_hits(&mut self.hits, ix + 122.0, cy, FieldId::PreloadUp);
        push_stepper_hits(&mut self.hits, ix + 278.0, cy, FieldId::PreloadDown);
        y += card2_h + 12.0;

        // 卡片 3：图片模式
        let card3_h = 148.0;
        let mut cy = y + 12.0 + 28.0;
        let seg_box = RectF::new(ix + 108.0, cy, ix + iw, cy + 28.0);
        let seg_w = seg_box.width() / 3.0;
        for idx in 0..FIT_PRESETS.len() {
            let sr = RectF::new(
                seg_box.left + idx as f32 * seg_w + 2.0,
                seg_box.top + 2.0,
                seg_box.left + (idx + 1) as f32 * seg_w - 2.0,
                seg_box.bottom - 2.0,
            );
            self.hits.push(HitRect {
                rect: sr,
                target: HitTarget::FitSeg(idx),
                in_footer: false,
            });
        }
        cy += 38.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + iw, cy + 28.0),
            target: HitTarget::ToggleDual,
            in_footer: false,
        });
        cy += 34.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + iw, cy + 28.0),
            target: HitTarget::ToggleRtl,
            in_footer: false,
        });
        y += card3_h + 12.0;

        // 卡片 4：启动与行为
        let card4_h = 144.0;
        let mut cy = y + 12.0 + 28.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + iw, cy + 28.0),
            target: HitTarget::ToggleFullscreen,
            in_footer: false,
        });
        cy += 34.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + iw, cy + 28.0),
            target: HitTarget::ToggleTruncate,
            in_footer: false,
        });
        cy += 34.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + iw, cy + 28.0),
            target: HitTarget::ToggleConfirmDel,
            in_footer: false,
        });
        y += card4_h + 12.0;

        // 卡片 5：文件关联
        let card5_h = 128.0;
        let cy = y + 12.0 + 26.0 + 46.0;
        self.hits.push(HitRect {
            rect: RectF::new(ix, cy, ix + 126.0, cy + 30.0),
            target: HitTarget::BtnAssoc,
            in_footer: false,
        });
        self.hits.push(HitRect {
            rect: RectF::new(ix + 136.0, cy, ix + 228.0, cy + 30.0),
            target: HitTarget::BtnUnassoc,
            in_footer: false,
        });
        y += card5_h + 20.0;

        self.content_height = (y - content_origin).max(body_h);
        let max_s = (self.content_height - body_h).max(0.0);
        if self.scroll_y > max_s {
            self.scroll_y = max_s;
        }

        // 底部固定按钮
        self.hits.push(HitRect {
            rect: RectF::new(w - 192.0, body_h + 13.0, w - 110.0, body_h + 45.0),
            target: HitTarget::BtnSave,
            in_footer: true,
        });
        self.hits.push(HitRect {
            rect: RectF::new(w - 100.0, body_h + 13.0, w - 18.0, body_h + 45.0),
            target: HitTarget::BtnCancel,
            in_footer: true,
        });
    }

    fn paint(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let cw = (rc.right - rc.left).max(0) as u32;
        let ch = (rc.bottom - rc.top).max(0) as u32;
        if cw > 0 && ch > 0 && self.gfx.phys_size() != (cw, ch) {
            self.gfx.resize(cw, ch);
        }

        self.rebuild_hits();
        let (w, h) = self.gfx.dip_size();
        let body_h = (h - FOOTER_H).max(100.0);

        let Some(ref g) = self.gfx.gpu else {
            return;
        };

        let c_bg = d2d_rgba(23, 23, 27, 255);
        let c_card = d2d_rgba(34, 34, 40, 255);
        let c_card_border = d2d_rgba(52, 52, 62, 255);
        let c_footer = d2d_rgba(28, 28, 33, 255);
        let c_text = d2d_rgba(238, 240, 244, 255);
        let c_sub = d2d_rgba(162, 166, 178, 255);
        let c_accent = d2d_rgba(68, 138, 255, 255);
        let c_accent_hover = d2d_rgba(92, 156, 255, 255);
        let c_input = d2d_rgba(24, 24, 29, 255);
        let c_btn = d2d_rgba(48, 48, 56, 255);
        let c_btn_hover = d2d_rgba(64, 64, 76, 255);

        unsafe {
            g.ctx.BeginDraw();
            g.ctx.SetTransform(&mat_identity());
            g.ctx.Clear(Some(&c_bg));
            let body_clip = RectF::new(0.0, 0.0, w, body_h).to_d2d();
            g.ctx
                .PushAxisAlignedClip(&body_clip, D2D1_ANTIALIAS_MODE_ALIASED);
        }

        let pad_x = 18.0;
        let card_w = (w - pad_x * 2.0 - 6.0).max(280.0);
        let mut y = 16.0 - self.scroll_y;
        let ix = pad_x + 16.0;
        let iw = card_w - 32.0;

        draw_text_s(
            g,
            "ComicViewer 设置",
            &g.fmt_title,
            RectF::new(pad_x, y, pad_x + card_w, y + 26.0),
            c_text,
        );
        y += 36.0;

        // 卡片 1：显示与外观
        let card1_h = 186.0;
        let card1 = RectF::new(pad_x, y, pad_x + card_w, y + card1_h);
        fill_rr_s(g, card1, 8.0, c_card);
        stroke_rr_s(g, card1, 8.0, c_card_border, 1.0);

        let mut cy = y + 12.0;
        draw_text_s(
            g,
            "显示与外观",
            &g.fmt_section,
            RectF::new(ix, cy, ix + iw, cy + 20.0),
            c_accent,
        );
        cy += 26.0;
        draw_text_s(
            g,
            "漫画图片宽度（阅读区宽度比例）",
            &g.fmt_label,
            RectF::new(ix, cy, ix + iw - 60.0, cy + 20.0),
            c_text,
        );
        let badge_r = RectF::new(ix + iw - 52.0, cy, ix + iw, cy + 22.0);
        fill_rr_s(g, badge_r, 11.0, d2d_rgba(68, 138, 255, 42));
        draw_text_s(
            g,
            &format!("{:.0}%", self.working.comic_width_ratio * 100.0),
            &g.fmt_label_center,
            badge_r,
            c_accent_hover,
        );
        cy += 26.0;

        let track_y = cy + 12.0;
        let track_r = self.slider_track_rect;
        fill_rr_s(g, track_r, 2.5, d2d_rgba(62, 62, 74, 255));
        let ratio = ((self.working.comic_width_ratio as f32 - 0.1) / 0.9).clamp(0.0, 1.0);
        let knob_x = track_r.left + ratio * track_r.width();
        fill_rr_s(
            g,
            RectF::new(track_r.left, track_r.top, knob_x, track_r.bottom),
            2.5,
            c_accent,
        );
        if self.hovered == HitTarget::WidthSlider || self.dragging_slider {
            fill_circle_s(g, knob_x, track_y, 10.5, d2d_rgba(68, 138, 255, 65));
        }
        fill_circle_s(g, knob_x, track_y, 7.0, d2d_rgba(245, 247, 252, 255));
        cy += 32.0;

        draw_numeric_row_s(
            g,
            ix,
            cy,
            iw,
            "漫画页面间距",
            FieldId::PageGap,
            &self.txt_gap,
            "px (0 ~ 40)",
            self.focused_field,
            self.hovered,
            c_text,
            c_sub,
            c_input,
            c_btn,
            c_btn_hover,
            c_accent,
        );
        cy += 36.0;

        draw_text_s(
            g,
            "背景色",
            &g.fmt_label,
            RectF::new(ix, cy, ix + 56.0, cy + 28.0),
            c_text,
        );
        let swatch_area_x = ix + 60.0;
        let swatch_gap = 6.0;
        let sw_w = ((iw - 60.0 - swatch_gap * 4.0) / 5.0).max(58.0);
        for (idx, (name, hex)) in BG_PRESETS.iter().enumerate() {
            let sx = swatch_area_x + idx as f32 * (sw_w + swatch_gap);
            let sr = RectF::new(sx, cy, sx + sw_w, cy + 28.0);
            let selected = self.working.background_color.eq_ignore_ascii_case(hex);
            let hovered = self.hovered == HitTarget::BgSwatch(idx);
            let bg = if selected {
                d2d_rgba(68, 138, 255, 45)
            } else if hovered {
                c_btn_hover
            } else {
                d2d_rgba(42, 42, 50, 255)
            };
            fill_rr_s(g, sr, 6.0, bg);
            stroke_rr_s(
                g,
                sr,
                6.0,
                if selected { c_accent } else { c_card_border },
                if selected { 1.5 } else { 1.0 },
            );
            let dot_col = d2d_color_from_hex(hex, d2d_rgba(26, 26, 26, 255));
            fill_circle_s(g, sr.left + 12.0, sr.top + 14.0, 5.5, dot_col);
            draw_text_s(
                g,
                name,
                &g.fmt_hint,
                RectF::new(sr.left + 21.0, sr.top, sr.right - 2.0, sr.bottom),
                c_text,
            );
        }
        y += card1_h + 12.0;

        // 卡片 2：滚动与预加载
        let card2_h = 152.0;
        let card2 = RectF::new(pad_x, y, pad_x + card_w, y + card2_h);
        fill_rr_s(g, card2, 8.0, c_card);
        stroke_rr_s(g, card2, 8.0, c_card_border, 1.0);
        let mut cy = y + 12.0;
        draw_text_s(
            g,
            "滚动与预加载",
            &g.fmt_section,
            RectF::new(ix, cy, ix + iw, cy + 20.0),
            c_accent,
        );
        cy += 28.0;
        draw_numeric_row_s(
            g,
            ix,
            cy,
            iw,
            "滚轮滚动步长",
            FieldId::ScrollStep,
            &self.txt_scroll_step,
            "px (50 ~ 5000)",
            self.focused_field,
            self.hovered,
            c_text,
            c_sub,
            c_input,
            c_btn,
            c_btn_hover,
            c_accent,
        );
        cy += 36.0;
        draw_numeric_row_s(
            g,
            ix,
            cy,
            iw,
            "自动滚动速度",
            FieldId::AutoSpeed,
            &self.txt_auto_speed,
            "px/s (20 ~ 3000, A键)",
            self.focused_field,
            self.hovered,
            c_text,
            c_sub,
            c_input,
            c_btn,
            c_btn_hover,
            c_accent,
        );
        cy += 36.0;
        draw_text_s(
            g,
            "漫画预加载",
            &g.fmt_label,
            RectF::new(ix, cy, ix + 98.0, cy + 28.0),
            c_text,
        );
        draw_text_s(
            g,
            "上",
            &g.fmt_label,
            RectF::new(ix + 102.0, cy, ix + 120.0, cy + 28.0),
            c_sub,
        );
        draw_stepper_input_s(
            g,
            ix + 122.0,
            cy,
            FieldId::PreloadUp,
            &self.txt_preload_up,
            self.focused_field,
            self.hovered,
            c_text,
            c_input,
            c_btn,
            c_btn_hover,
            c_accent,
        );
        draw_text_s(
            g,
            "页   下",
            &g.fmt_label,
            RectF::new(ix + 228.0, cy, ix + 276.0, cy + 28.0),
            c_sub,
        );
        draw_stepper_input_s(
            g,
            ix + 278.0,
            cy,
            FieldId::PreloadDown,
            &self.txt_preload_down,
            self.focused_field,
            self.hovered,
            c_text,
            c_input,
            c_btn,
            c_btn_hover,
            c_accent,
        );
        draw_text_s(
            g,
            "页 (0~50)",
            &g.fmt_hint,
            RectF::new(ix + 384.0, cy, ix + iw, cy + 28.0),
            c_sub,
        );
        y += card2_h + 12.0;

        // 卡片 3：图片模式
        let card3_h = 148.0;
        let card3 = RectF::new(pad_x, y, pad_x + card_w, y + card3_h);
        fill_rr_s(g, card3, 8.0, c_card);
        stroke_rr_s(g, card3, 8.0, c_card_border, 1.0);
        let mut cy = y + 12.0;
        draw_text_s(
            g,
            "图片模式",
            &g.fmt_section,
            RectF::new(ix, cy, ix + iw, cy + 20.0),
            c_accent,
        );
        cy += 28.0;
        draw_text_s(
            g,
            "默认适应方式",
            &g.fmt_label,
            RectF::new(ix, cy, ix + 104.0, cy + 28.0),
            c_text,
        );
        let seg_box = RectF::new(ix + 108.0, cy, ix + iw, cy + 28.0);
        fill_rr_s(g, seg_box, 6.0, c_input);
        stroke_rr_s(g, seg_box, 6.0, c_card_border, 1.0);
        let seg_w = seg_box.width() / 3.0;
        for (idx, (label, mode)) in FIT_PRESETS.iter().enumerate() {
            let sr = RectF::new(
                seg_box.left + idx as f32 * seg_w + 2.0,
                seg_box.top + 2.0,
                seg_box.left + (idx + 1) as f32 * seg_w - 2.0,
                seg_box.bottom - 2.0,
            );
            let active = self.working.fit_mode == *mode;
            let hovered = self.hovered == HitTarget::FitSeg(idx);
            if active {
                fill_rr_s(g, sr, 4.5, c_accent);
            } else if hovered {
                fill_rr_s(g, sr, 4.5, c_btn_hover);
            }
            draw_text_s(
                g,
                label,
                &g.fmt_label_center,
                sr,
                if active {
                    d2d_rgba(255, 255, 255, 255)
                } else {
                    c_sub
                },
            );
        }
        cy += 38.0;
        draw_toggle_row_s(
            g,
            ix,
            cy,
            iw,
            "双页并排显示（快捷键 D）",
            self.working.dual_page_mode,
            self.hovered == HitTarget::ToggleDual,
            c_text,
            c_accent,
        );
        cy += 34.0;
        draw_toggle_row_s(
            g,
            ix,
            cy,
            iw,
            "双页从右到左排列 · 日漫顺序（快捷键 M）",
            self.working.right_to_left,
            self.hovered == HitTarget::ToggleRtl,
            c_text,
            c_accent,
        );
        y += card3_h + 12.0;

        // 卡片 4：启动与行为
        let card4_h = 144.0;
        let card4 = RectF::new(pad_x, y, pad_x + card_w, y + card4_h);
        fill_rr_s(g, card4, 8.0, c_card);
        stroke_rr_s(g, card4, 8.0, c_card_border, 1.0);
        let mut cy = y + 12.0;
        draw_text_s(
            g,
            "启动与行为",
            &g.fmt_section,
            RectF::new(ix, cy, ix + iw, cy + 20.0),
            c_accent,
        );
        cy += 28.0;
        draw_toggle_row_s(
            g,
            ix,
            cy,
            iw,
            "打开软件时自动全屏",
            self.working.start_fullscreen,
            self.hovered == HitTarget::ToggleFullscreen,
            c_text,
            c_accent,
        );
        cy += 34.0;
        draw_toggle_row_s(
            g,
            ix,
            cy,
            iw,
            "打开单张图片时丢弃其前面的图片（仅向后翻页）",
            self.working.truncate_before_start_file,
            self.hovered == HitTarget::ToggleTruncate,
            c_text,
            c_accent,
        );
        cy += 34.0;
        draw_toggle_row_s(
            g,
            ix,
            cy,
            iw,
            "删除图片移入回收站前弹出确认提示",
            self.working.confirm_before_delete,
            self.hovered == HitTarget::ToggleConfirmDel,
            c_text,
            c_accent,
        );
        y += card4_h + 12.0;

        // 卡片 5：文件关联
        let card5_h = 128.0;
        let card5 = RectF::new(pad_x, y, pad_x + card_w, y + card5_h);
        fill_rr_s(g, card5, 8.0, c_card);
        stroke_rr_s(g, card5, 8.0, c_card_border, 1.0);
        let mut cy = y + 12.0;
        draw_text_s(
            g,
            "文件关联",
            &g.fmt_section,
            RectF::new(ix, cy, ix + iw, cy + 20.0),
            c_accent,
        );
        cy += 26.0;
        let (dot_color, status_msg) = if self.assoc_registered && self.assoc_matches {
            (
                d2d_rgba(74, 222, 128, 255),
                "已写入本机关联条目（路径匹配当前程序）。系统默认应用仍需在 Windows 设置里手动选择。",
            )
        } else if self.assoc_registered {
            (
                d2d_rgba(251, 191, 36, 255),
                "检测到已注册的关联条目指向旧路径（便携程序可能已移动），请重新点击「关联图片类型」更新路径。",
            )
        } else {
            (
                d2d_rgba(148, 152, 166, 255),
                "尚未注册。注册后会出现在系统「默认应用」候选列表中。",
            )
        };
        fill_circle_s(g, ix + 5.0, cy + 8.0, 4.0, dot_color);
        draw_text_s(
            g,
            status_msg,
            &g.fmt_wrap,
            RectF::new(ix + 16.0, cy, ix + iw, cy + 40.0),
            c_sub,
        );
        cy += 46.0;

        draw_pill_btn_s(
            g,
            RectF::new(ix, cy, ix + 126.0, cy + 30.0),
            "关联图片类型",
            self.hovered == HitTarget::BtnAssoc,
            d2d_rgba(46, 78, 124, 255),
            d2d_rgba(62, 102, 158, 255),
            true,
        );
        draw_pill_btn_s(
            g,
            RectF::new(ix + 136.0, cy, ix + 228.0, cy + 30.0),
            "取消关联",
            self.hovered == HitTarget::BtnUnassoc,
            c_btn,
            c_btn_hover,
            self.assoc_registered,
        );

        // 细暗色滚动条
        if self.content_height > body_h {
            let max_s = (self.content_height - body_h).max(1.0);
            let thumb_h = ((body_h / self.content_height) * body_h).clamp(28.0, body_h - 8.0);
            let ratio = (self.scroll_y / max_s).clamp(0.0, 1.0);
            let ty = 4.0 + ratio * (body_h - thumb_h - 8.0);
            fill_rr_s(
                g,
                RectF::new(w - 8.0, ty, w - 3.0, ty + thumb_h),
                2.5,
                d2d_rgba(255, 255, 255, 72),
            );
        }

        unsafe {
            g.ctx.PopAxisAlignedClip();
        }

        // 底部固定操作栏
        fill_rect_s(g, RectF::new(0.0, body_h, w, h), c_footer);
        fill_rect_s(
            g,
            RectF::new(0.0, body_h, w, body_h + 1.0),
            c_card_border,
        );

        if let Some(ref err) = self.error_banner {
            draw_text_s(
                g,
                err,
                &g.fmt_hint,
                RectF::new(18.0, body_h + 10.0, w - 196.0, h - 10.0),
                d2d_rgba(255, 118, 118, 255),
            );
        }

        draw_pill_btn_s(
            g,
            RectF::new(w - 192.0, body_h + 13.0, w - 110.0, body_h + 45.0),
            "保存",
            self.hovered == HitTarget::BtnSave,
            c_accent,
            c_accent_hover,
            true,
        );
        draw_pill_btn_s(
            g,
            RectF::new(w - 100.0, body_h + 13.0, w - 18.0, body_h + 45.0),
            "取消",
            self.hovered == HitTarget::BtnCancel,
            c_btn,
            c_btn_hover,
            true,
        );

        let lost = unsafe {
            if g.ctx.EndDraw(None, None).is_err() {
                true
            } else {
                let hr = g.swap_chain.Present(1, DXGI_PRESENT(0));
                hr.is_err() && hr != DXGI_STATUS_OCCLUDED
            }
        };
        if lost {
            self.gfx.recreate_if_lost();
        }
    }

    fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        let (_, h) = self.gfx.dip_size();
        let in_footer_y = y >= (h - FOOTER_H);
        for item in self.hits.iter().rev() {
            if item.in_footer == in_footer_y && item.rect.contains(x, y) {
                return item.target;
            }
        }
        HitTarget::None
    }

    fn pos_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let x = (lparam.0 as i32 & 0xFFFF) as i16 as f32;
        let y = ((lparam.0 as i32 >> 16) & 0xFFFF) as i16 as f32;
        let s = self.gfx.dpi_scale();
        (x / s, y / s)
    }

    fn on_click(&mut self, x: f32, y: f32) -> DeferredDlgAction {
        let hit = self.hit_test(x, y);
        match hit {
            HitTarget::WidthSlider => {
                self.focused_field = None;
                self.dragging_slider = true;
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.update_slider_from_x(x);
            }
            HitTarget::Field(id) => {
                self.focused_field = Some(id);
            }
            HitTarget::StepMinus(id) => {
                self.focused_field = Some(id);
                self.step_field(id, -1);
            }
            HitTarget::StepPlus(id) => {
                self.focused_field = Some(id);
                self.step_field(id, 1);
            }
            HitTarget::BgSwatch(idx) => {
                self.focused_field = None;
                if let Some((_, hex)) = BG_PRESETS.get(idx) {
                    self.working.background_color = (*hex).to_string();
                }
            }
            HitTarget::FitSeg(idx) => {
                self.focused_field = None;
                if let Some((_, mode)) = FIT_PRESETS.get(idx) {
                    self.working.fit_mode = *mode;
                }
            }
            HitTarget::ToggleDual => {
                self.focused_field = None;
                self.working.dual_page_mode = !self.working.dual_page_mode;
            }
            HitTarget::ToggleRtl => {
                self.focused_field = None;
                self.working.right_to_left = !self.working.right_to_left;
            }
            HitTarget::ToggleFullscreen => {
                self.focused_field = None;
                self.working.start_fullscreen = !self.working.start_fullscreen;
            }
            HitTarget::ToggleTruncate => {
                self.focused_field = None;
                self.working.truncate_before_start_file = !self.working.truncate_before_start_file;
            }
            HitTarget::ToggleConfirmDel => {
                self.focused_field = None;
                self.working.confirm_before_delete = !self.working.confirm_before_delete;
            }
            HitTarget::BtnAssoc => {
                self.focused_field = None;
                return DeferredDlgAction::RegisterAssoc;
            }
            HitTarget::BtnUnassoc if self.assoc_registered => {
                self.focused_field = None;
                return DeferredDlgAction::UnregisterAssoc;
            }
            HitTarget::BtnSave => {
                if self.try_commit() {
                    return DeferredDlgAction::CloseSave;
                }
            }
            HitTarget::BtnCancel => {
                return DeferredDlgAction::CloseCancel;
            }
            _ => {
                self.focused_field = None;
            }
        }
        self.request_redraw();
        DeferredDlgAction::None
    }
}

fn push_stepper_hits(hits: &mut Vec<HitRect>, x: f32, y: f32, id: FieldId) {
    hits.push(HitRect {
        rect: RectF::new(x, y, x + 24.0, y + 28.0),
        target: HitTarget::StepMinus(id),
        in_footer: false,
    });
    hits.push(HitRect {
        rect: RectF::new(x + 26.0, y, x + 78.0, y + 28.0),
        target: HitTarget::Field(id),
        in_footer: false,
    });
    hits.push(HitRect {
        rect: RectF::new(x + 80.0, y, x + 104.0, y + 28.0),
        target: HitTarget::StepPlus(id),
        in_footer: false,
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_numeric_row_s(
    g: &SettingsGpu,
    x: f32,
    y: f32,
    w: f32,
    label: &str,
    id: FieldId,
    text: &str,
    hint: &str,
    focused_field: Option<FieldId>,
    hovered: HitTarget,
    c_text: D2D1_COLOR_F,
    c_sub: D2D1_COLOR_F,
    c_input: D2D1_COLOR_F,
    c_btn: D2D1_COLOR_F,
    c_btn_hover: D2D1_COLOR_F,
    c_accent: D2D1_COLOR_F,
) {
    draw_text_s(
        g,
        label,
        &g.fmt_label,
        RectF::new(x, y, x + 106.0, y + 28.0),
        c_text,
    );
    draw_stepper_input_s(
        g,
        x + 108.0,
        y,
        id,
        text,
        focused_field,
        hovered,
        c_text,
        c_input,
        c_btn,
        c_btn_hover,
        c_accent,
    );
    draw_text_s(
        g,
        hint,
        &g.fmt_hint,
        RectF::new(x + 220.0, y, x + w, y + 28.0),
        c_sub,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_stepper_input_s(
    g: &SettingsGpu,
    x: f32,
    y: f32,
    id: FieldId,
    text: &str,
    focused_field: Option<FieldId>,
    hovered: HitTarget,
    c_text: D2D1_COLOR_F,
    c_input: D2D1_COLOR_F,
    c_btn: D2D1_COLOR_F,
    c_btn_hover: D2D1_COLOR_F,
    c_accent: D2D1_COLOR_F,
) {
    let minus_r = RectF::new(x, y, x + 24.0, y + 28.0);
    let box_r = RectF::new(x + 26.0, y, x + 78.0, y + 28.0);
    let plus_r = RectF::new(x + 80.0, y, x + 104.0, y + 28.0);

    let focused = focused_field == Some(id);
    fill_rr_s(
        g,
        minus_r,
        5.0,
        if hovered == HitTarget::StepMinus(id) {
            c_btn_hover
        } else {
            c_btn
        },
    );
    draw_text_s(g, "−", &g.fmt_label_center, minus_r, c_text);

    fill_rr_s(g, box_r, 5.0, c_input);
    stroke_rr_s(
        g,
        box_r,
        5.0,
        if focused {
            c_accent
        } else {
            d2d_rgba(62, 62, 74, 255)
        },
        if focused { 1.5 } else { 1.0 },
    );
    if focused {
        let mut with_caret = String::with_capacity(text.len() + 1);
        with_caret.push_str(text);
        with_caret.push('|');
        draw_text_s(g, &with_caret, &g.fmt_label_center, box_r, c_text);
    } else {
        draw_text_s(g, text, &g.fmt_label_center, box_r, c_text);
    }

    fill_rr_s(
        g,
        plus_r,
        5.0,
        if hovered == HitTarget::StepPlus(id) {
            c_btn_hover
        } else {
            c_btn
        },
    );
    draw_text_s(g, "+", &g.fmt_label_center, plus_r, c_text);
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row_s(
    g: &SettingsGpu,
    x: f32,
    y: f32,
    w: f32,
    label: &str,
    checked: bool,
    hovered: bool,
    c_text: D2D1_COLOR_F,
    c_accent: D2D1_COLOR_F,
) {
    if hovered {
        fill_rr_s(
            g,
            RectF::new(x - 6.0, y, x + w + 6.0, y + 28.0),
            6.0,
            d2d_rgba(255, 255, 255, 14),
        );
    }
    draw_text_s(
        g,
        label,
        &g.fmt_label,
        RectF::new(x, y, x + w - 48.0, y + 28.0),
        c_text,
    );
    let sw = RectF::new(x + w - 38.0, y + 4.0, x + w, y + 24.0);
    fill_rr_s(
        g,
        sw,
        10.0,
        if checked {
            c_accent
        } else {
            d2d_rgba(64, 64, 76, 255)
        },
    );
    let knob_x = if checked { sw.right - 10.0 } else { sw.left + 10.0 };
    fill_circle_s(g, knob_x, sw.top + 10.0, 7.0, d2d_rgba(248, 250, 255, 255));
}

fn draw_pill_btn_s(
    g: &SettingsGpu,
    r: RectF,
    text: &str,
    hovered: bool,
    base: D2D1_COLOR_F,
    hover: D2D1_COLOR_F,
    enabled: bool,
) {
    let bg = if !enabled {
        d2d_rgba(40, 40, 46, 255)
    } else if hovered {
        hover
    } else {
        base
    };
    let fg = if enabled {
        d2d_rgba(244, 246, 252, 255)
    } else {
        d2d_rgba(120, 122, 132, 255)
    };
    fill_rr_s(g, r, 6.0, bg);
    draw_text_s(g, text, &g.fmt_label_center, r, fg);
}

/// 打开 Direct2D 现代深色设置窗口（按值传参避免跨模态循环 `&mut` 别名，复用主窗口 GPU 设备）。
/// 返回 `Some(new_config)` 表示用户保存，`None` 表示取消或中止。
pub fn show_settings_dialog(
    owner: HWND,
    initial: AppConfig,
    shared: Option<(ID3D11Device, ID2D1Device, IDWriteFactory)>,
) -> Option<AppConfig> {
    let class_name = w!("ComicViewerRustD2dSettingsWnd");
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let dpi_u32 = GetDpiForWindow(owner).max(96);
        let (icon_big, icon_sm) = load_app_icons(hinst, dpi_u32);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: hinst,
            hIcon: icon_big,
            hIconSm: icon_sm,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let scale = dpi_u32 as f32 / 96.0;
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let mut adj = RECT {
            left: 0,
            top: 0,
            right: (DLG_DIP_W * scale).round() as i32,
            bottom: (DLG_DIP_H * scale).round() as i32,
        };
        let _ = AdjustWindowRectExForDpi(&mut adj, style, false, WINDOW_EX_STYLE(0), dpi_u32);
        let win_w = adj.right - adj.left;
        let win_h = adj.bottom - adj.top;

        // 居中于父窗口所在显示器工作区（正确支持主屏左侧/上方的负坐标副屏）
        let mon = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let work = mi.rcWork;

        let mut owner_rc = RECT::default();
        let _ = GetWindowRect(owner, &mut owner_rc);
        let cx = owner_rc.left + ((owner_rc.right - owner_rc.left) - win_w) / 2;
        let cy = owner_rc.top + ((owner_rc.bottom - owner_rc.top) - win_h) / 2;
        let x = cx.clamp(work.left, (work.right - win_w).max(work.left));
        let y = cy.clamp(work.top, (work.bottom - win_h).max(work.top));

        // 隐藏创建，等深色标题栏和 D2D 就绪后再 ShowWindow，消除白色闪烁
        let Ok(dlg) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("ComicViewer 设置"),
            style,
            x,
            y,
            win_w,
            win_h,
            owner,
            HMENU::default(),
            hinst,
            None,
        ) else {
            return None;
        };

        let dark: BOOL = true.into();
        let _ = DwmSetWindowAttribute(
            dlg,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );

        let actual_dpi = GetDpiForWindow(dlg).max(96) as f32;
        let mut rc = RECT::default();
        let _ = GetClientRect(dlg, &mut rc);
        let phys_w = (rc.right - rc.left).max(1) as u32;
        let phys_h = (rc.bottom - rc.top).max(1) as u32;

        let Ok(gfx) = SettingsGfx::new(dlg, phys_w, phys_h, actual_dpi, shared) else {
            let _ = DestroyWindow(dlg);
            return None;
        };

        let mut working = initial;
        working.sanitize();

        let mut st = SettingsState {
            hwnd: dlg,
            owner,
            gfx,
            txt_gap: format!("{:.0}", working.comic_page_gap),
            txt_scroll_step: format!("{:.0}", working.scroll_step_pixels),
            txt_auto_speed: format!("{:.0}", working.auto_scroll_speed),
            txt_preload_up: working.preload_up_count.to_string(),
            txt_preload_down: working.preload_down_count.to_string(),
            working,
            saved: false,
            closed: false,
            focused_field: None,
            hovered: HitTarget::None,
            mouse_tracked: false,
            last_mouse_dip: (0.0, 0.0),
            dragging_slider: false,
            slider_track_rect: RectF::default(),
            scroll_y: 0.0,
            content_height: DLG_DIP_H,
            hits: Vec::with_capacity(32),
            assoc_registered: false,
            assoc_matches: false,
            error_banner: None,
        };
        st.refresh_assoc();
        st.rebuild_hits();

        let state_box = Box::new(RefCell::new(st));
        let state_ptr = Box::into_raw(state_box);
        SetWindowLongPtrW(dlg, GWLP_USERDATA, state_ptr as isize);

        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetForegroundWindow(dlg);
        let _ = InvalidateRect(dlg, None, false);

        let mut msg = MSG::default();
        let mut quit_code: Option<i32> = None;
        loop {
            if (*state_ptr).borrow().closed {
                break;
            }
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                if r.0 == 0 && msg.message == WM_QUIT {
                    quit_code = Some(msg.wParam.0 as i32);
                }
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 先恢复父窗口再销毁子窗（遵循 Win32 模态窗 Z-order 规范，防止焦点跳到其它软件）
        let _ = EnableWindow(owner, true);
        if !(*state_ptr).borrow().closed {
            let _ = DestroyWindow(dlg);
        }
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = SetForegroundWindow(owner);

        let final_state = Box::from_raw(state_ptr).into_inner();

        // 若模态期间收到 WM_QUIT，重新投递给主循环，避免挂死不退出
        if let Some(code) = quit_code {
            PostQuitMessage(code);
        }

        if final_state.saved {
            let mut res = final_state.working;
            res.sanitize();
            Some(res)
        } else {
            None
        }
    }
}

unsafe fn close_dialog_clean(hwnd: HWND, owner: HWND) {
    // 严格先 EnableWindow(owner, true) 再 DestroyWindow(hwnd)
    let _ = EnableWindow(owner, true);
    let _ = DestroyWindow(hwnd);
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<SettingsState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }

    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let mut deferred = DeferredDlgAction::None;
    let mut unhandled = false;
    let owner_hwnd;

    {
        let Ok(mut st) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        owner_hwnd = st.owner;

        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                st.paint();
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                st.gfx.resize(w, h);
                st.rebuild_hits();
                st.request_redraw();
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as f32;
                st.gfx.set_dpi(new_dpi);
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    let r = *suggested;
                    // 在持有可变借用外调用 SetWindowPos 避免同步 WM_SIZE 重入冲突
                    drop(st);
                    let _ = SetWindowPos(
                        hwnd,
                        HWND::default(),
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOOWNERZORDER,
                    );
                }
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                if !st.mouse_tracked {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    st.mouse_tracked = true;
                }
                let (x, y) = st.pos_dip(lparam);
                st.last_mouse_dip = (x, y);
                if st.dragging_slider {
                    st.update_slider_from_x(x);
                    st.request_redraw();
                } else {
                    let hit = st.hit_test(x, y);
                    if hit != st.hovered {
                        st.hovered = hit;
                        st.request_redraw();
                    }
                }
                return LRESULT(0);
            }
            WM_MOUSELEAVE => {
                st.mouse_tracked = false;
                if st.hovered != HitTarget::None {
                    st.hovered = HitTarget::None;
                    st.request_redraw();
                }
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                if st.dragging_slider {
                    st.dragging_slider = false;
                    st.request_redraw();
                }
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let (x, y) = st.pos_dip(lparam);
                deferred = st.on_click(x, y);
            }
            WM_LBUTTONUP => {
                if st.dragging_slider {
                    st.dragging_slider = false;
                    let _ = ReleaseCapture();
                    st.request_redraw();
                }
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as i16) as f32;
                let (_, h) = st.gfx.dip_size();
                let body_h = (h - FOOTER_H).max(100.0);
                let max_s = (st.content_height - body_h).max(0.0);
                st.scroll_y = (st.scroll_y - (delta / 120.0) * 56.0).clamp(0.0, max_s);
                st.rebuild_hits();
                let (mx, my) = st.last_mouse_dip;
                st.hovered = st.hit_test(mx, my);
                st.request_redraw();
                return LRESULT(0);
            }
            WM_KEYDOWN => {
                let vk = (wparam.0 & 0xFFFF) as u16;
                if vk == VK_ESCAPE.0 {
                    deferred = DeferredDlgAction::CloseCancel;
                } else if vk == VK_RETURN.0 {
                    if st.try_commit() {
                        deferred = DeferredDlgAction::CloseSave;
                    } else {
                        st.request_redraw();
                    }
                } else if vk == VK_TAB.0 {
                    let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                    let next_field = match (st.focused_field, shift) {
                        (Some(f), false) => f.next(),
                        (Some(f), true) => f.prev(),
                        (None, false) => FieldId::PageGap,
                        (None, true) => FieldId::PreloadDown,
                    };
                    st.focused_field = Some(next_field);
                    st.ensure_field_visible(next_field);
                    st.request_redraw();
                } else if vk == VK_BACK.0 {
                    if let Some(id) = st.focused_field {
                        st.field_text_mut(id).pop();
                        st.error_banner = None;
                        st.request_redraw();
                    }
                }
            }
            WM_CHAR => {
                if let Some(id) = st.focused_field {
                    if let Some(c) = char::from_u32(wparam.0 as u32) {
                        if c.is_ascii_digit() {
                            let s = st.field_text_mut(id);
                            if s.len() < 5 {
                                s.push(c);
                                st.error_banner = None;
                                st.request_redraw();
                            }
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                deferred = DeferredDlgAction::CloseCancel;
            }
            WM_DESTROY => {
                st.closed = true;
                return LRESULT(0);
            }
            _ => {
                unhandled = true;
            }
        }
    }

    if unhandled {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    // 在释放 RefMut<SettingsState> 后执行可能触发重入的 Win32 模态/销毁调用
    match deferred {
        DeferredDlgAction::None => {}
        DeferredDlgAction::CloseSave => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.saved = true;
            }
            close_dialog_clean(hwnd, owner_hwnd);
        }
        DeferredDlgAction::CloseCancel => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.saved = false;
            }
            close_dialog_clean(hwnd, owner_hwnd);
        }
        DeferredDlgAction::RegisterAssoc => {
            match file_assoc::register_and_open_settings() {
                Ok(opened) => {
                    if let Ok(mut st) = (*ptr).try_borrow_mut() {
                        st.refresh_assoc();
                        st.request_redraw();
                    }
                    let msg_txt = if opened {
                        "已注册图片类型关联。\n请在打开的「默认应用」列表中选择 ComicViewer 作为默认图片查看器。"
                    } else {
                        "已注册图片类型关联，但未能自动打开 Windows 设置页。\n请手动前往「设置 → 应用 → 默认应用」选择 ComicViewer。"
                    };
                    show_message_box(hwnd, "提示", msg_txt, MB_OK | MB_ICONINFORMATION);
                }
                Err(e) => {
                    if let Ok(mut st) = (*ptr).try_borrow_mut() {
                        st.refresh_assoc();
                        st.request_redraw();
                    }
                    show_message_box(
                        hwnd,
                        "错误",
                        &format!("关联失败：{e}"),
                        MB_OK | MB_ICONERROR,
                    );
                }
            }
        }
        DeferredDlgAction::UnregisterAssoc => {
            file_assoc::unregister();
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.refresh_assoc();
                st.request_redraw();
            }
            show_message_box(
                hwnd,
                "提示",
                "已移除本软件写入的图片关联条目。",
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    LRESULT(0)
}
