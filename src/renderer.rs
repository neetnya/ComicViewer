use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::core::{w, Interface};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::{DXGI_STATUS_OCCLUDED, FALSE, HMODULE, HWND, RECT, S_OK};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_COMPOSITE_MODE_SOURCE_OVER,
    D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1,
    ID2D1SolidColorBrush, D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGISwapChain1, IDXGISurface,
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_PRESENT_TEST, DXGI_SCALING_NONE,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::cache::ByteLruCache;
use crate::config::ViewMode;
use crate::decoder::DecodedImage;
use crate::navigation::paths_equal_ci;
use crate::win32_helpers::d2d_rgba;

pub const TOP_BAR_HEIGHT: f32 = 34.0;
pub const SIDEBAR_WIDTH: f32 = 240.0;
pub const SIDEBAR_ITEM_HEIGHT: f32 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TextureKey {
    pub path: PathBuf,
    pub max_width: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented,
    Occluded,
    DeviceLost,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectF {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(&self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(&self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }

    pub fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }
}

/// 所有界面区域与交互按钮的单一布局真源（DIP 逻辑像素），渲染与鼠标命中测试共用。
#[derive(Debug, Clone, Copy, Default)]
pub struct UiLayout {
    pub client_w: f32,
    pub client_h: f32,
    pub content_rect: RectF,
    pub top_bar_rect: RectF,
    pub top_page_rect: RectF,
    pub title_rect: RectF,
    pub btn_delete_rect: RectF,
    pub btn_mode_rect: RectF,
    pub btn_settings_rect: RectF,
    pub btn_help_rect: RectF,
    pub sidebar_rect: RectF,
    pub sidebar_title_rect: RectF,
    pub btn_up_rect: RectF,
    pub folder_list_rect: RectF,
    pub status_bar_rect: RectF,
    pub toast_rect: RectF,
    pub jump_overlay_rect: RectF,
    pub jump_box_rect: RectF,
    pub jump_slider_rect: RectF,
    pub jump_go_rect: RectF,
    pub jump_close_rect: RectF,
    pub help_card_rect: RectF,
    pub help_close_rect: RectF,
}

impl UiLayout {
    pub fn compute(
        client_w: f32,
        client_h: f32,
        fullscreen: bool,
        mode: ViewMode,
        topbar_visible: bool,
    ) -> Self {
        let w = client_w.max(1.0);
        let h = client_h.max(1.0);

        let content_rect = if fullscreen {
            RectF::new(0.0, 0.0, w, h)
        } else {
            RectF::new(SIDEBAR_WIDTH, TOP_BAR_HEIGHT, w, h)
        };

        let top_bar_rect = RectF::new(0.0, 0.0, w, TOP_BAR_HEIGHT);
        let top_page_rect = RectF::new(10.0, 4.0, 108.0, TOP_BAR_HEIGHT - 4.0);

        let mut rx = w - 8.0;
        let btn_help_rect = RectF::new(rx - 30.0, 4.0, rx, 30.0);
        rx -= 36.0;
        let btn_settings_rect = RectF::new(rx - 56.0, 4.0, rx, 30.0);
        rx -= 62.0;
        let btn_mode_rect = RectF::new(rx - 86.0, 4.0, rx, 30.0);
        rx -= 92.0;
        let btn_delete_rect = if mode == ViewMode::Image {
            let r = RectF::new(rx - 58.0, 4.0, rx, 30.0);
            rx -= 64.0;
            r
        } else {
            RectF::default()
        };

        let title_rect = RectF::new(112.0, 0.0, rx.max(116.0), TOP_BAR_HEIGHT);

        // 全屏且顶栏同时显示时，侧栏下移 TOP_BAR_HEIGHT 避免顶栏遮住侧栏标题
        let sb_top = if !fullscreen || topbar_visible {
            TOP_BAR_HEIGHT
        } else {
            0.0
        };
        let sidebar_rect = RectF::new(0.0, sb_top, SIDEBAR_WIDTH, h);
        let sidebar_title_rect = RectF::new(14.0, sb_top + 8.0, SIDEBAR_WIDTH - 10.0, sb_top + 34.0);
        let btn_up_rect = RectF::new(8.0, sb_top + 38.0, SIDEBAR_WIDTH - 8.0, sb_top + 66.0);
        let folder_list_rect = RectF::new(0.0, sb_top + 74.0, SIDEBAR_WIDTH, h);

        let status_w = 280.0_f32.min((w - 24.0).max(120.0));
        let status_bar_rect = RectF::new(w - status_w - 12.0, h - 38.0, w - 12.0, h - 12.0);

        let toast_w = 320.0_f32.min((w - 40.0).max(160.0));
        let toast_rect = RectF::new(
            (w - toast_w) * 0.5,
            h - 82.0,
            (w + toast_w) * 0.5,
            h - 48.0,
        );

        let jump_w = 480.0_f32.min((w - 24.0).max(320.0));
        let jump_h = 48.0;
        let jx = (w - jump_w) * 0.5;
        let jy = h - 52.0 - jump_h;
        let jump_overlay_rect = RectF::new(jx, jy, jx + jump_w, jy + jump_h);
        let jump_box_rect = RectF::new(jx + 74.0, jy + 11.0, jx + 132.0, jy + 37.0);
        let jump_slider_rect = RectF::new(jx + 206.0, jy + 12.0, jx + jump_w - 102.0, jy + 36.0);
        let jump_go_rect = RectF::new(jx + jump_w - 92.0, jy + 11.0, jx + jump_w - 40.0, jy + 37.0);
        let jump_close_rect =
            RectF::new(jx + jump_w - 34.0, jy + 11.0, jx + jump_w - 8.0, jy + 37.0);

        let help_w = 560.0_f32.min((w - 40.0).max(320.0));
        let help_h = 400.0_f32.min((h - 40.0).max(260.0));
        let hx = (w - help_w) * 0.5;
        let hy = (h - help_h) * 0.5;
        let help_card_rect = RectF::new(hx, hy, hx + help_w, hy + help_h);
        let help_close_rect = RectF::new(
            hx + help_w - 142.0,
            hy + help_h - 48.0,
            hx + help_w - 22.0,
            hy + help_h - 18.0,
        );

        Self {
            client_w: w,
            client_h: h,
            content_rect,
            top_bar_rect,
            top_page_rect,
            title_rect,
            btn_delete_rect,
            btn_mode_rect,
            btn_settings_rect,
            btn_help_rect,
            sidebar_rect,
            sidebar_title_rect,
            btn_up_rect,
            folder_list_rect,
            status_bar_rect,
            toast_rect,
            jump_overlay_rect,
            jump_box_rect,
            jump_slider_rect,
            jump_go_rect,
            jump_close_rect,
            help_card_rect,
            help_close_rect,
        }
    }
}

/// 动态 GIF 绘制引用（携带帧代数 `frame_gen`，GPU 仅在换帧时复用更新显存）。
pub struct GifFrameRef<'a> {
    pub path: &'a Path,
    pub frame_gen: u64,
    pub image: &'a DecodedImage,
}

/// 漫画模式单页绘制项。
pub struct ComicDrawSlice<'a> {
    pub key: TextureKey,
    pub y_in_content: f32,
    pub display_w: f32,
    pub display_h: f32,
    pub gif: Option<GifFrameRef<'a>>,
}

/// 图片模式绘制状态。
pub struct ImageModeDrawState<'a> {
    pub primary_key: Option<TextureKey>,
    pub primary_gif: Option<GifFrameRef<'a>>,
    pub primary_orig_size: Option<(u32, u32)>,
    pub secondary_key: Option<TextureKey>,
    pub secondary_gif: Option<GifFrameRef<'a>>,
    pub secondary_orig_size: Option<(u32, u32)>,
    pub dual_page: bool,
    pub rotation_deg: f32,
    pub effective_scale: f32,
    pub pan_x: f32,
    pub pan_y: f32,
}

/// 侧栏列表绘制项。
pub struct SidebarRenderItem<'a> {
    pub name: &'a str,
    pub count_text: &'a str,
    pub is_current: bool,
    pub is_selected: bool,
    pub is_hovered: bool,
}

/// 单帧渲染所需的全部只读视图快照。
pub struct RenderFrame<'a> {
    pub layout: &'a UiLayout,
    pub bg_color: D2D1_COLOR_F,
    pub mode: ViewMode,
    /// 连续滚动/拖动期间用 LINEAR 保满帧，静止瞬间切回 HIGH_QUALITY_CUBIC 保锐利
    pub is_moving: bool,
    pub comic_slices: &'a [ComicDrawSlice<'a>],
    pub image_state: Option<ImageModeDrawState<'a>>,
    pub show_top_bar: bool,
    pub top_page_text: &'a str,
    pub title_text: &'a str,
    pub hovered_btn: HoveredButton,
    pub show_sidebar: bool,
    pub sidebar_title: &'a str,
    pub sidebar_up_enabled: bool,
    pub sidebar_items: &'a [SidebarRenderItem<'a>],
    pub sidebar_scroll_y: f32,
    pub show_status_bar: bool,
    pub status_text: &'a str,
    pub show_toast: bool,
    pub toast_text: &'a str,
    pub show_jump_overlay: bool,
    pub jump_input_text: &'a str,
    pub jump_total_pages: usize,
    pub jump_slider_ratio: f32,
    pub show_help_overlay: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoveredButton {
    #[default]
    None,
    Delete,
    ToggleMode,
    Settings,
    Help,
    SidebarUp,
    JumpGo,
    JumpClose,
    HelpClose,
}

struct GpuDeviceState {
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    _d2d_factory: ID2D1Factory1,
    d2d_device: ID2D1Device,
    d2d_ctx: ID2D1DeviceContext,
    swap_chain: IDXGISwapChain1,
    dwrite: IDWriteFactory,
    fmt_ui: IDWriteTextFormat,
    fmt_ui_center: IDWriteTextFormat,
    fmt_ui_right: IDWriteTextFormat,
    fmt_bold: IDWriteTextFormat,
    fmt_small: IDWriteTextFormat,
    fmt_help: IDWriteTextFormat,
    brush: ID2D1SolidColorBrush,
    max_bitmap_size: u32,
}

/// Direct3D 11 + Direct2D 1.1 + DirectWrite GPU 渲染器：
/// - `Option<GpuDeviceState>` 确保设备丢失时先释放旧 FLIP_DISCARD 交换链再重建；
/// - 硬件失败自动回退 WARP 软渲染；
/// - `SetMaximumFrameLatency(1)` 降低滚动跟手延迟；
/// - 内置确定性显存 LRU 静态纹理池 + GIF 帧纹理复用池（零重复分配）。
pub struct D2dRenderer {
    hwnd: HWND,
    gpu: Option<GpuDeviceState>,
    dpi: f32,
    phys_w: u32,
    phys_h: u32,
    gpu_textures: ByteLruCache<TextureKey, ID2D1Bitmap1>,
    gif_textures: HashMap<PathBuf, (u64, ID2D1Bitmap1)>,
}

impl D2dRenderer {
    pub fn new(hwnd: HWND, phys_w: u32, phys_h: u32, dpi: f32) -> windows::core::Result<Self> {
        let mut renderer = Self {
            hwnd,
            gpu: None,
            dpi: dpi.max(96.0),
            phys_w: phys_w.max(1),
            phys_h: phys_h.max(1),
            gpu_textures: ByteLruCache::new(512 * 1024 * 1024),
            gif_textures: HashMap::new(),
        };
        renderer.init_gpu_state()?;
        Ok(renderer)
    }

    fn init_gpu_state(&mut self) -> windows::core::Result<()> {
        unsafe {
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];

            let mut d3d_device = None;
            let mut d3d_context = None;
            let hw_res = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                Some(&mut d3d_context),
            );
            if hw_res.is_err() {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    None,
                    Some(&mut d3d_context),
                )?;
            }
            let d3d_device = d3d_device.unwrap();
            let d3d_context = d3d_context.unwrap();

            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            if let Ok(dev1) = d3d_device.cast::<IDXGIDevice1>() {
                let _ = dev1.SetMaximumFrameLatency(1);
            }
            let adapter = dxgi_device.GetAdapter()?;
            let dxgi_factory: IDXGIFactory2 = adapter.GetParent()?;

            let d2d_factory: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
            let d2d_ctx = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let max_bitmap_size = d2d_ctx.GetMaximumBitmapSize().max(2048);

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
                BufferCount: 3,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };

            let swap_chain =
                dxgi_factory.CreateSwapChainForHwnd(&d3d_device, self.hwnd, &desc, None, None)?;
            let _ = dxgi_factory.MakeWindowAssociation(self.hwnd, DXGI_MWA_NO_ALT_ENTER);

            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;

            let fmt_ui = create_text_format(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_ui_center = create_text_format(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_ui_right = create_text_format(
                &dwrite,
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_TRAILING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_bold = create_text_format(
                &dwrite,
                15.0,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_small = create_text_format(
                &dwrite,
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_help = create_text_format(
                &dwrite,
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                false,
            )?;

            let brush = d2d_ctx.CreateSolidColorBrush(&d2d_rgba(255, 255, 255, 255), None)?;

            self.gpu = Some(GpuDeviceState {
                d3d_device,
                d3d_context,
                _d2d_factory: d2d_factory,
                d2d_device,
                d2d_ctx,
                swap_chain,
                dwrite,
                fmt_ui,
                fmt_ui_center,
                fmt_ui_right,
                fmt_bold,
                fmt_small,
                fmt_help,
                brush,
                max_bitmap_size,
            });
            self.bind_swap_chain_target()?;
            self.warmup_pipelines();
            Ok(())
        }
    }

    /// 供设置窗口复用的共享 GPU/DWrite 句柄，避免额外分配一套 D3D11/D2D 设备。
    pub fn shared_handles(&self) -> Option<(ID3D11Device, ID2D1Device, IDWriteFactory)> {
        let g = self.gpu.as_ref()?;
        Some((
            g.d3d_device.clone(),
            g.d2d_device.clone(),
            g.dwrite.clone(),
        ))
    }

    /// 预热 LINEAR 与 HIGH_QUALITY_CUBIC 采样管线，避免首次滚动现场编译着色器导致瞬卡。
    fn warmup_pipelines(&self) {
        let Some(g) = self.gpu.as_ref() else {
            return;
        };
        let dummy = DecodedImage {
            width: 4,
            height: 4,
            orig_width: 4,
            orig_height: 4,
            premul_bgra: vec![0u8; 4 * 4 * 4],
        };
        let Some(bmp) = create_d2d_bitmap_on(g, &dummy) else {
            return;
        };
        unsafe {
            g.d2d_ctx.BeginDraw();
            g.d2d_ctx.SetTransform(&mat_identity());
            let r = RectF::new(0.0, 0.0, 4.0, 4.0);
            draw_bitmap_hq_on(g, &bmp, r, mat_identity(), true);
            draw_bitmap_hq_on(g, &bmp, r, mat_identity(), false);
            let _ = g.d2d_ctx.EndDraw(None, None);
            g.d3d_context.Flush();
        }
    }

    pub fn dpi_scale(&self) -> f32 {
        self.dpi / 96.0
    }

    pub fn phys_size(&self) -> (u32, u32) {
        (self.phys_w, self.phys_h)
    }

    pub fn set_dpi(&mut self, dpi: f32) {
        self.dpi = dpi.max(96.0);
        if let Some(ref g) = self.gpu {
            unsafe {
                g.d2d_ctx.SetDpi(self.dpi, self.dpi);
            }
        }
        let _ = self.bind_swap_chain_target();
    }

    pub fn resize(&mut self, phys_w: u32, phys_h: u32) -> windows::core::Result<()> {
        let w = phys_w.max(1);
        let h = phys_h.max(1);
        if w == self.phys_w && h == self.phys_h {
            return Ok(());
        }
        let Some(ref g) = self.gpu else {
            self.phys_w = w;
            self.phys_h = h;
            return Ok(());
        };
        unsafe {
            g.d2d_ctx.SetTarget(None);
            g.d3d_context.ClearState();
            g.d3d_context.Flush();
            if let Err(e) = g.swap_chain.ResizeBuffers(
                0,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            ) {
                self.phys_w = 0;
                self.phys_h = 0;
                return Err(e);
            }
        }
        self.phys_w = w;
        self.phys_h = h;
        self.bind_swap_chain_target()
    }

    fn bind_swap_chain_target(&mut self) -> windows::core::Result<()> {
        let Some(ref g) = self.gpu else {
            return Ok(());
        };
        unsafe {
            let back_buffer: IDXGISurface = g.swap_chain.GetBuffer(0)?;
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
            let target = g
                .d2d_ctx
                .CreateBitmapFromDxgiSurface(&back_buffer, Some(&props))?;
            g.d2d_ctx.SetTarget(&target);
            g.d2d_ctx.SetDpi(self.dpi, self.dpi);
            Ok(())
        }
    }

    pub fn has_gpu_texture(&self, key: &TextureKey) -> bool {
        self.gpu_textures.contains_key(key)
    }

    pub fn remove_textures_for_path(&mut self, path: &Path) {
        self.gpu_textures
            .remove_matching(|k| paths_equal_ci(&k.path, path));
        self.gif_textures.retain(|p, _| !paths_equal_ci(p, path));
    }

    pub fn prune_gif_textures(&mut self, active_paths: &HashSet<PathBuf>) {
        self.gif_textures.retain(|k, _| active_paths.contains(k));
    }

    /// 上传静态图像到 GPU 纹理 LRU（不强行每次 Flush，批量上传完按需调 `flush_uploads`）。
    pub fn upload_texture(&mut self, key: TextureKey, img: &DecodedImage) -> bool {
        let Some(ref g) = self.gpu else {
            return false;
        };
        if let Some(bmp) = create_d2d_bitmap_on(g, img) {
            self.gpu_textures.insert(key, bmp, img.byte_size());
            true
        } else {
            false
        }
    }

    /// 静止期预加载纹理完成后显式刷新一次命令缓冲，让 WDDM 异步 DMA 换入显存。
    pub fn flush_uploads(&self) {
        if let Some(ref g) = self.gpu {
            unsafe {
                g.d3d_context.Flush();
            }
        }
    }

    /// 遮挡恢复探测：返回 `true` 表示窗口已恢复可见可正常 VSync 呈现。
    pub fn test_occlusion_cleared(&self) -> bool {
        let Some(ref g) = self.gpu else {
            return false;
        };
        unsafe { g.swap_chain.Present(0, DXGI_PRESENT_TEST) == S_OK }
    }

    /// 正确执行设备丢失恢复：先彻底释放旧 FLIP_DISCARD 交换链与全部显存纹理，再按最新客户区尺寸重建设备。
    pub fn recreate_if_lost(&mut self) -> windows::core::Result<()> {
        self.gpu_textures.clear();
        self.gif_textures.clear();
        if let Some(old) = self.gpu.take() {
            unsafe {
                old.d2d_ctx.SetTarget(None);
                old.d3d_context.ClearState();
                old.d3d_context.Flush();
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
        self.init_gpu_state()
    }

    /// 获取或复用 GIF 的 GPU 纹理：帧代数未变直接零开销复用，换帧时优先原地 `CopyFromMemory`。
    fn acquire_gif_bitmap(&mut self, gif: &GifFrameRef<'_>) -> Option<ID2D1Bitmap1> {
        if let Some((cached_gen, bmp)) = self.gif_textures.get_mut(gif.path) {
            if *cached_gen == gif.frame_gen {
                return Some(bmp.clone());
            }
            let sz = unsafe { bmp.GetPixelSize() };
            if sz.width == gif.image.width && sz.height == gif.image.height {
                let expected = (gif.image.width as usize)
                    .checked_mul(gif.image.height as usize)?
                    .checked_mul(4)?;
                if gif.image.premul_bgra.len() >= expected {
                    let ok = unsafe {
                        bmp.CopyFromMemory(
                            None,
                            gif.image.premul_bgra.as_ptr() as *const c_void,
                            gif.image.width * 4,
                        )
                        .is_ok()
                    };
                    if ok {
                        *cached_gen = gif.frame_gen;
                        return Some(bmp.clone());
                    }
                }
            }
        }

        let g = self.gpu.as_ref()?;
        let bmp = create_d2d_bitmap_on(g, gif.image)?;
        self.gif_textures
            .insert(gif.path.to_path_buf(), (gif.frame_gen, bmp.clone()));
        Some(bmp)
    }

    /// 执行一整帧 GPU 绘制与 VSync 呈现，返回明确状态供外层处理遮挡或设备丢失。
    pub fn render(&mut self, frame: &RenderFrame<'_>) -> PresentOutcome {
        if self.gpu.is_none() {
            return PresentOutcome::DeviceLost;
        }

        // 先在 BeginDraw 之前同步更新本帧需要的 GIF GPU 纹理，避免借用冲突
        let mut comic_bmps: Vec<Option<ID2D1Bitmap1>> = Vec::with_capacity(frame.comic_slices.len());
        if frame.mode == ViewMode::Comic {
            for slice in frame.comic_slices {
                let bmp = if let Some(ref gif) = slice.gif {
                    self.acquire_gif_bitmap(gif)
                } else {
                    self.gpu_textures.get(&slice.key).cloned()
                };
                comic_bmps.push(bmp);
            }
        }

        let (img_primary_bmp, img_secondary_bmp) = if let Some(ref st) = frame.image_state {
            let b1 = if let Some(ref gif) = st.primary_gif {
                self.acquire_gif_bitmap(gif)
            } else if let Some(ref k) = st.primary_key {
                self.gpu_textures.get(k).cloned()
            } else {
                None
            };
            let b2 = if st.dual_page {
                if let Some(ref gif) = st.secondary_gif {
                    self.acquire_gif_bitmap(gif)
                } else if let Some(ref k) = st.secondary_key {
                    self.gpu_textures.get(k).cloned()
                } else {
                    None
                }
            } else {
                None
            };
            (b1, b2)
        } else {
            (None, None)
        };

        let Some(ref g) = self.gpu else {
            return PresentOutcome::DeviceLost;
        };

        unsafe {
            g.d2d_ctx.BeginDraw();
            g.d2d_ctx.SetTransform(&mat_identity());
            g.d2d_ctx.Clear(Some(&frame.bg_color));

            let clip_rect = frame.layout.content_rect.to_d2d();
            g.d2d_ctx
                .PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_ALIASED);

            match frame.mode {
                ViewMode::Comic => draw_comic_mode_on(g, frame, &comic_bmps),
                ViewMode::Image => {
                    draw_image_mode_on(g, frame, img_primary_bmp.as_ref(), img_secondary_bmp.as_ref())
                }
            }

            g.d2d_ctx.PopAxisAlignedClip();
            g.d2d_ctx.SetTransform(&mat_identity());

            if frame.show_sidebar {
                draw_sidebar_on(g, frame);
            }
            if frame.show_top_bar {
                draw_top_bar_on(g, frame);
            }
            if frame.show_status_bar && !frame.status_text.is_empty() {
                draw_status_bar_on(g, frame);
            }
            if frame.show_jump_overlay {
                draw_jump_overlay_on(g, frame);
            }
            if frame.show_help_overlay {
                draw_help_overlay_on(g, frame);
            }
            if frame.show_toast && !frame.toast_text.is_empty() {
                draw_toast_on(g, frame);
            }

            if g.d2d_ctx.EndDraw(None, None).is_err() {
                return PresentOutcome::DeviceLost;
            }

            let hr = g.swap_chain.Present(1, DXGI_PRESENT(0));
            if hr == DXGI_STATUS_OCCLUDED {
                PresentOutcome::Occluded
            } else if hr.is_err() {
                PresentOutcome::DeviceLost
            } else {
                PresentOutcome::Presented
            }
        }
    }
}

fn create_d2d_bitmap_on(g: &GpuDeviceState, img: &DecodedImage) -> Option<ID2D1Bitmap1> {
    if img.width == 0
        || img.height == 0
        || img.width > g.max_bitmap_size
        || img.height > g.max_bitmap_size
    {
        return None;
    }
    let pitch = img.width.checked_mul(4)?;
    let expected = (pitch as usize).checked_mul(img.height as usize)?;
    if img.premul_bgra.len() < expected {
        return None;
    }

    let size = D2D_SIZE_U {
        width: img.width,
        height: img.height,
    };
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    unsafe {
        g.d2d_ctx
            .CreateBitmap(
                size,
                Some(img.premul_bgra.as_ptr() as *const c_void),
                pitch,
                &props,
            )
            .ok()
    }
}

fn draw_comic_mode_on(
    g: &GpuDeviceState,
    frame: &RenderFrame<'_>,
    bmps: &[Option<ID2D1Bitmap1>],
) {
    let content = frame.layout.content_rect;
    for (slice, bmp_opt) in frame.comic_slices.iter().zip(bmps.iter()) {
        let x = content.left + (content.width() - slice.display_w) * 0.5;
        let y = content.top + slice.y_in_content;
        let dst = RectF::new(x, y, x + slice.display_w, y + slice.display_h);
        if let Some(bmp) = bmp_opt {
            draw_bitmap_hq_on(g, bmp, dst, mat_identity(), frame.is_moving);
        } else {
            fill_rect_on(g, dst, d2d_rgba(38, 38, 38, 255));
        }
    }
}

fn draw_image_mode_on(
    g: &GpuDeviceState,
    frame: &RenderFrame<'_>,
    primary_bmp: Option<&ID2D1Bitmap1>,
    secondary_bmp: Option<&ID2D1Bitmap1>,
) {
    let Some(ref st) = frame.image_state else {
        return;
    };
    let content = frame.layout.content_rect;
    let view_w = content.width();
    let view_h = content.height();
    if view_w <= 1.0 || view_h <= 1.0 {
        return;
    }

    let cx = content.left + view_w * 0.5;
    let cy = content.top + view_h * 0.5;
    let view_xf = mat_mul(
        mat_mul(
            mat_mul(mat_translate(-cx, -cy), mat_rotate_deg(st.rotation_deg)),
            mat_scale(st.effective_scale, st.effective_scale),
        ),
        mat_translate(cx + st.pan_x, cy + st.pan_y),
    );

    let rot_quad = ((st.rotation_deg.round() as i32).rem_euclid(360)) / 90;
    let swapped = rot_quad == 1 || rot_quad == 3;

    if st.dual_page && secondary_bmp.is_some() {
        if let (Some(b1), Some(b2)) = (primary_bmp, secondary_bmp) {
            let (bw1, bh1) = bitmap_pixel_size(b1, st.primary_orig_size);
            let (bw2, bh2) = bitmap_pixel_size(b2, st.secondary_orig_size);
            // 统一组合外框按同一比例缩放两张页，确保 FitWindow/FitWidth/ActualSize 与 app.rs 完全一致
            let total_w = bw1 + bw2 + 4.0;
            let max_h = bh1.max(bh2);
            let (fit_w, fit_h) = if swapped {
                (max_h, total_w)
            } else {
                (total_w, max_h)
            };
            let s = (view_w / fit_w).min(view_h / fit_h);
            let dw1 = bw1 * s;
            let dh1 = bh1 * s;
            let dw2 = bw2 * s;
            let dh2 = bh2 * s;
            let gap = 4.0 * s.min(1.0);
            let pair_w = dw1 + gap + dw2;
            let left0 = cx - pair_w * 0.5;

            let dst1 = RectF::new(left0, cy - dh1 * 0.5, left0 + dw1, cy + dh1 * 0.5);
            let dst2 = RectF::new(
                left0 + dw1 + gap,
                cy - dh2 * 0.5,
                left0 + dw1 + gap + dw2,
                cy + dh2 * 0.5,
            );
            draw_bitmap_hq_on(g, b1, dst1, view_xf, frame.is_moving);
            draw_bitmap_hq_on(g, b2, dst2, view_xf, frame.is_moving);
        }
    } else if let Some(b1) = primary_bmp {
        let (bw, bh) = bitmap_pixel_size(b1, st.primary_orig_size);
        // 旋转 90°/270° 时按旋转后的外接宽高做 FitWindow 适配，防止上下裁切
        let (fit_w, fit_h) = if swapped { (bh, bw) } else { (bw, bh) };
        let s = (view_w / fit_w).min(view_h / fit_h);
        let dw = bw * s;
        let dh = bh * s;
        let dst = RectF::new(cx - dw * 0.5, cy - dh * 0.5, cx + dw * 0.5, cy + dh * 0.5);
        draw_bitmap_hq_on(g, b1, dst, view_xf, frame.is_moving);
    }
}

fn draw_bitmap_hq_on(
    g: &GpuDeviceState,
    bmp: &ID2D1Bitmap1,
    dst: RectF,
    outer_xf: Matrix3x2,
    fast_motion: bool,
) {
    unsafe {
        let px = bmp.GetPixelSize();
        if px.width == 0 || px.height == 0 {
            return;
        }
        let sx = dst.width() / px.width as f32;
        let sy = dst.height() / px.height as f32;
        let img_xf = Matrix3x2 {
            M11: sx,
            M12: 0.0,
            M21: 0.0,
            M22: sy,
            M31: dst.left,
            M32: dst.top,
        };
        let combined = mat_mul(img_xf, outer_xf);
        let interp = if fast_motion {
            D2D1_INTERPOLATION_MODE_LINEAR
        } else {
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC
        };
        g.d2d_ctx.SetTransform(&combined);
        g.d2d_ctx.DrawImage(
            bmp,
            None,
            None,
            interp,
            D2D1_COMPOSITE_MODE_SOURCE_OVER,
        );
        g.d2d_ctx.SetTransform(&mat_identity());
    }
}

fn draw_top_bar_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let l = frame.layout;
    fill_rect_on(g, l.top_bar_rect, d2d_rgba(24, 24, 24, 210));

    draw_text_on(
        g,
        frame.top_page_text,
        &g.fmt_small,
        l.top_page_rect,
        d2d_rgba(187, 187, 187, 255),
    );
    draw_text_on(
        g,
        frame.title_text,
        &g.fmt_ui_center,
        l.title_rect,
        d2d_rgba(238, 238, 238, 255),
    );

    if frame.mode == ViewMode::Image {
        draw_button_on(
            g,
            l.btn_delete_rect,
            "删除",
            frame.hovered_btn == HoveredButton::Delete,
            d2d_rgba(0, 0, 0, 0),
            true,
        );
    }
    let mode_label = if frame.mode == ViewMode::Comic {
        "图片模式"
    } else {
        "漫画模式"
    };
    draw_button_on(
        g,
        l.btn_mode_rect,
        mode_label,
        frame.hovered_btn == HoveredButton::ToggleMode,
        d2d_rgba(0, 0, 0, 0),
        true,
    );
    draw_button_on(
        g,
        l.btn_settings_rect,
        "设置",
        frame.hovered_btn == HoveredButton::Settings,
        d2d_rgba(0, 0, 0, 0),
        true,
    );
    draw_button_on(
        g,
        l.btn_help_rect,
        "?",
        frame.hovered_btn == HoveredButton::Help,
        d2d_rgba(0, 0, 0, 0),
        true,
    );
}

fn draw_sidebar_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let l = frame.layout;
    fill_rect_on(g, l.sidebar_rect, d2d_rgba(43, 43, 43, 250));
    fill_rect_on(
        g,
        RectF::new(
            l.sidebar_rect.right - 1.0,
            l.sidebar_rect.top,
            l.sidebar_rect.right,
            l.sidebar_rect.bottom,
        ),
        d2d_rgba(68, 68, 68, 255),
    );

    draw_text_on(
        g,
        frame.sidebar_title,
        &g.fmt_bold,
        l.sidebar_title_rect,
        d2d_rgba(238, 238, 238, 255),
    );
    draw_button_on(
        g,
        l.btn_up_rect,
        "↑ 返回上一级",
        frame.hovered_btn == HoveredButton::SidebarUp && frame.sidebar_up_enabled,
        d2d_rgba(52, 52, 52, 180),
        frame.sidebar_up_enabled,
    );

    let list = l.folder_list_rect;
    unsafe {
        let clip = list.to_d2d();
        g.d2d_ctx
            .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
    }

    let total_items = frame.sidebar_items.len();
    let first_idx = ((frame.sidebar_scroll_y / SIDEBAR_ITEM_HEIGHT).floor() as isize).max(0) as usize;
    let visible_count = ((list.height() / SIDEBAR_ITEM_HEIGHT).ceil() as usize) + 2;
    let last_idx = (first_idx + visible_count).min(total_items);

    for idx in first_idx..last_idx {
        let item = &frame.sidebar_items[idx];
        let y = list.top + (idx as f32) * SIDEBAR_ITEM_HEIGHT - frame.sidebar_scroll_y;
        let row_rect = RectF::new(
            list.left + 4.0,
            y + 1.0,
            list.right - 8.0,
            y + SIDEBAR_ITEM_HEIGHT - 1.0,
        );

        let bg = if item.is_selected {
            Some(d2d_rgba(85, 104, 136, 255))
        } else if item.is_current {
            Some(d2d_rgba(51, 80, 109, 255))
        } else if item.is_hovered {
            Some(d2d_rgba(58, 58, 58, 255))
        } else {
            None
        };
        if let Some(c) = bg {
            fill_rounded_rect_on(g, row_rect, 3.0, c);
        }

        let count_w = if item.count_text.is_empty() { 0.0 } else { 42.0 };
        let name_rect = RectF::new(
            row_rect.left + 8.0,
            row_rect.top,
            row_rect.right - count_w - 6.0,
            row_rect.bottom,
        );
        draw_text_on(
            g,
            item.name,
            &g.fmt_ui,
            name_rect,
            d2d_rgba(255, 255, 255, 255),
        );

        if !item.count_text.is_empty() {
            let count_rect = RectF::new(
                row_rect.right - count_w,
                row_rect.top,
                row_rect.right - 6.0,
                row_rect.bottom,
            );
            draw_text_on(
                g,
                item.count_text,
                &g.fmt_ui_right,
                count_rect,
                d2d_rgba(148, 148, 148, 255),
            );
        }
    }

    let total_h = total_items as f32 * SIDEBAR_ITEM_HEIGHT;
    if total_h > list.height() && list.height() > 16.0 {
        let thumb_h = ((list.height() / total_h) * list.height()).clamp(24.0, list.height());
        let max_scroll = (total_h - list.height()).max(1.0);
        let ratio = (frame.sidebar_scroll_y / max_scroll).clamp(0.0, 1.0);
        let thumb_y = list.top + ratio * (list.height() - thumb_h);
        let thumb = RectF::new(list.right - 6.0, thumb_y, list.right - 2.0, thumb_y + thumb_h);
        fill_rounded_rect_on(g, thumb, 2.0, d2d_rgba(255, 255, 255, 96));
    }

    unsafe {
        g.d2d_ctx.PopAxisAlignedClip();
    }
}

fn draw_status_bar_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let r = frame.layout.status_bar_rect;
    fill_rounded_rect_on(g, r, 6.0, d2d_rgba(0, 0, 0, 155));
    let text_r = RectF::new(r.left + 10.0, r.top, r.right - 10.0, r.bottom);
    draw_text_on(
        g,
        frame.status_text,
        &g.fmt_small,
        text_r,
        d2d_rgba(238, 238, 238, 255),
    );
}

fn draw_toast_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let r = frame.layout.toast_rect;
    fill_rounded_rect_on(g, r, 6.0, d2d_rgba(0, 0, 0, 205));
    draw_text_on(
        g,
        frame.toast_text,
        &g.fmt_ui_center,
        r,
        d2d_rgba(238, 238, 238, 255),
    );
}

fn draw_jump_overlay_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let l = frame.layout;
    fill_rounded_rect_on(g, l.jump_overlay_rect, 8.0, d2d_rgba(34, 34, 34, 235));
    stroke_rounded_rect_on(g, l.jump_overlay_rect, 8.0, d2d_rgba(85, 85, 85, 255), 1.0);

    let label_r = RectF::new(
        l.jump_overlay_rect.left + 14.0,
        l.jump_overlay_rect.top,
        l.jump_box_rect.left - 4.0,
        l.jump_overlay_rect.bottom,
    );
    draw_text_on(
        g,
        "跳转到第",
        &g.fmt_ui,
        label_r,
        d2d_rgba(221, 221, 221, 255),
    );

    fill_rounded_rect_on(g, l.jump_box_rect, 4.0, d2d_rgba(51, 51, 51, 255));
    stroke_rounded_rect_on(g, l.jump_box_rect, 4.0, d2d_rgba(110, 140, 180, 255), 1.0);
    draw_text_on(
        g,
        frame.jump_input_text,
        &g.fmt_ui_center,
        l.jump_box_rect,
        d2d_rgba(240, 240, 240, 255),
    );

    let total_txt = format!("/ {} 页", frame.jump_total_pages.max(1));
    let total_r = RectF::new(
        l.jump_box_rect.right + 6.0,
        l.jump_overlay_rect.top,
        l.jump_slider_rect.left - 6.0,
        l.jump_overlay_rect.bottom,
    );
    draw_text_on(
        g,
        &total_txt,
        &g.fmt_small,
        total_r,
        d2d_rgba(170, 170, 170, 255),
    );

    let cy = (l.jump_slider_rect.top + l.jump_slider_rect.bottom) * 0.5;
    let track = RectF::new(
        l.jump_slider_rect.left,
        cy - 2.0,
        l.jump_slider_rect.right,
        cy + 2.0,
    );
    fill_rounded_rect_on(g, track, 2.0, d2d_rgba(90, 90, 90, 255));
    let ratio = frame.jump_slider_ratio.clamp(0.0, 1.0);
    let fill_x = l.jump_slider_rect.left + ratio * l.jump_slider_rect.width();
    let active_track = RectF::new(l.jump_slider_rect.left, cy - 2.0, fill_x, cy + 2.0);
    fill_rounded_rect_on(g, active_track, 2.0, d2d_rgba(88, 136, 186, 255));
    let knob = RectF::new(fill_x - 6.0, cy - 7.0, fill_x + 6.0, cy + 7.0);
    fill_rounded_rect_on(g, knob, 6.0, d2d_rgba(235, 235, 235, 255));

    draw_button_on(
        g,
        l.jump_go_rect,
        "跳转",
        frame.hovered_btn == HoveredButton::JumpGo,
        d2d_rgba(58, 90, 122, 255),
        true,
    );
    draw_button_on(
        g,
        l.jump_close_rect,
        "×",
        frame.hovered_btn == HoveredButton::JumpClose,
        d2d_rgba(58, 58, 58, 200),
        true,
    );
}

fn draw_help_overlay_on(g: &GpuDeviceState, frame: &RenderFrame<'_>) {
    let l = frame.layout;
    fill_rect_on(
        g,
        RectF::new(0.0, 0.0, l.client_w, l.client_h),
        d2d_rgba(0, 0, 0, 175),
    );
    fill_rounded_rect_on(g, l.help_card_rect, 8.0, d2d_rgba(34, 34, 34, 252));
    stroke_rounded_rect_on(g, l.help_card_rect, 8.0, d2d_rgba(85, 85, 85, 255), 1.0);

    let title_r = RectF::new(
        l.help_card_rect.left + 22.0,
        l.help_card_rect.top + 16.0,
        l.help_card_rect.right - 22.0,
        l.help_card_rect.top + 44.0,
    );
    draw_text_on(
        g,
        "快捷键与操作说明",
        &g.fmt_bold,
        title_r,
        d2d_rgba(255, 255, 255, 255),
    );

    let body = concat!(
        "【通用导航】\n",
        "F11：切换全屏   |   Esc：退出全屏 / 关闭浮层\n",
        "← / PageUp / Shift+空格 / W：上一页（首页→上一本）\n",
        "→ / PageDown / 空格 / S / Enter：下一页（末页→下一本）\n",
        "Home / End：首张 / 末张   |   G：快速跳转页码   |   F1：帮助\n\n",
        "【漫画模式】\n",
        "滚轮：平滑滚动   |   Ctrl+滚轮：调整图片宽度（记忆）\n",
        "A：开关自动滚动   |   + / -：增减自动滚动速度   |   右键：功能菜单\n\n",
        "【图片模式】\n",
        "左键：下一张（放大后拖动平移）   |   右键：上一张   |   Shift+右键：功能菜单\n",
        "Ctrl+滚轮：以光标为中心临时缩放   |   1 / 2 / 3：适应窗口 / 适应宽度 / 1:1\n",
        "Q / R / 0：左旋 90° / 右旋 90° / 重置旋转与缩放\n",
        "D：双页并排开关   |   M：日漫从右到左   |   Delete：移入回收站"
    );
    let body_r = RectF::new(
        l.help_card_rect.left + 22.0,
        l.help_card_rect.top + 52.0,
        l.help_card_rect.right - 22.0,
        l.help_close_rect.top - 10.0,
    );
    draw_text_on(g, body, &g.fmt_help, body_r, d2d_rgba(221, 221, 221, 255));

    draw_button_on(
        g,
        l.help_close_rect,
        "关闭 (Esc / F1)",
        frame.hovered_btn == HoveredButton::HelpClose,
        d2d_rgba(58, 58, 58, 255),
        true,
    );
}

fn draw_button_on(
    g: &GpuDeviceState,
    rect: RectF,
    text: &str,
    hovered: bool,
    base_bg: D2D1_COLOR_F,
    enabled: bool,
) {
    let bg = if hovered && enabled {
        d2d_rgba(255, 255, 255, 68)
    } else {
        base_bg
    };
    if bg.a > 0.01 {
        fill_rounded_rect_on(g, rect, 4.0, bg);
    }
    let fg = if enabled {
        d2d_rgba(238, 238, 238, 255)
    } else {
        d2d_rgba(140, 140, 140, 160)
    };
    draw_text_on(g, text, &g.fmt_ui_center, rect, fg);
}

fn fill_rect_on(g: &GpuDeviceState, rect: RectF, color: D2D1_COLOR_F) {
    unsafe {
        g.brush.SetColor(&color);
        let r = rect.to_d2d();
        g.d2d_ctx.FillRectangle(&r, &g.brush);
    }
}

fn fill_rounded_rect_on(g: &GpuDeviceState, rect: RectF, radius: f32, color: D2D1_COLOR_F) {
    unsafe {
        g.brush.SetColor(&color);
        let rr = D2D1_ROUNDED_RECT {
            rect: rect.to_d2d(),
            radiusX: radius,
            radiusY: radius,
        };
        g.d2d_ctx.FillRoundedRectangle(&rr, &g.brush);
    }
}

fn stroke_rounded_rect_on(
    g: &GpuDeviceState,
    rect: RectF,
    radius: f32,
    color: D2D1_COLOR_F,
    width: f32,
) {
    unsafe {
        g.brush.SetColor(&color);
        let rr = D2D1_ROUNDED_RECT {
            rect: rect.to_d2d(),
            radiusX: radius,
            radiusY: radius,
        };
        g.d2d_ctx.DrawRoundedRectangle(&rr, &g.brush, width, None);
    }
}

/// 使用 128 长度栈缓冲编码 UTF-16，常规 UI 标签零堆分配；超长文本才回退 Vec。
fn draw_text_on(
    g: &GpuDeviceState,
    text: &str,
    format: &IDWriteTextFormat,
    rect: RectF,
    color: D2D1_COLOR_F,
) {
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
        g.brush.SetColor(&color);
        let r = rect.to_d2d();
        if !overflow {
            g.d2d_ctx.DrawText(
                &stack[..len],
                format,
                &r,
                &g.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        } else {
            let wide: Vec<u16> = text.encode_utf16().collect();
            g.d2d_ctx.DrawText(
                &wide,
                format,
                &r,
                &g.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

fn bitmap_pixel_size(bmp: &ID2D1Bitmap1, orig_override: Option<(u32, u32)>) -> (f32, f32) {
    if let Some((w, h)) = orig_override {
        if w > 0 && h > 0 {
            return (w as f32, h as f32);
        }
    }
    let sz = unsafe { bmp.GetPixelSize() };
    ((sz.width.max(1)) as f32, (sz.height.max(1)) as f32)
}

fn create_text_format(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    valign: windows::Win32::Graphics::DirectWrite::DWRITE_PARAGRAPH_ALIGNMENT,
    ellipsis: bool,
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
        if ellipsis {
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let sign = dwrite.CreateEllipsisTrimmingSign(&fmt)?;
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            fmt.SetTrimming(&trimming, &sign)?;
        } else {
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        }
        Ok(fmt)
    }
}

pub fn mat_identity() -> Matrix3x2 {
    Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: 0.0,
        M32: 0.0,
    }
}

fn mat_translate(tx: f32, ty: f32) -> Matrix3x2 {
    Matrix3x2 {
        M11: 1.0,
        M12: 0.0,
        M21: 0.0,
        M22: 1.0,
        M31: tx,
        M32: ty,
    }
}

fn mat_scale(sx: f32, sy: f32) -> Matrix3x2 {
    Matrix3x2 {
        M11: sx,
        M12: 0.0,
        M21: 0.0,
        M22: sy,
        M31: 0.0,
        M32: 0.0,
    }
}

fn mat_rotate_deg(deg: f32) -> Matrix3x2 {
    let rad = deg.to_radians();
    let (s, c) = rad.sin_cos();
    Matrix3x2 {
        M11: c,
        M12: s,
        M21: -s,
        M22: c,
        M31: 0.0,
        M32: 0.0,
    }
}

fn mat_mul(a: Matrix3x2, b: Matrix3x2) -> Matrix3x2 {
    Matrix3x2 {
        M11: a.M11 * b.M11 + a.M12 * b.M21,
        M12: a.M11 * b.M12 + a.M12 * b.M22,
        M21: a.M21 * b.M11 + a.M22 * b.M21,
        M22: a.M21 * b.M12 + a.M22 * b.M22,
        M31: a.M31 * b.M11 + a.M32 * b.M21 + b.M31,
        M32: a.M31 * b.M12 + a.M32 * b.M22 + b.M32,
    }
}

#[allow(dead_code)]
pub fn d2d_point(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}
