use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, InvalidateRect, MonitorFromWindow, ScreenToClient,
    ValidateRect, MONITORINFO, MONITOR_DEFAULTTONEAREST, PAINTSTRUCT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_ADD, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
    VK_END, VK_ESCAPE, VK_F1, VK_F11, VK_HOME, VK_LEFT, VK_NEXT, VK_NUMPAD0, VK_NUMPAD1,
    VK_NUMPAD2, VK_NUMPAD3, VK_OEM_4, VK_OEM_6, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_UP,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DefWindowProcW, DestroyMenu, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, GetWindowPlacement, IsZoomed, KillTimer, PostQuitMessage, SendMessageW,
    SetTimer, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, TrackPopupMenu,
    GWL_STYLE, GWLP_USERDATA, HTCAPTION, IDYES, MB_ICONQUESTION, MB_ICONWARNING, MB_YESNO,
    MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SWP_FRAMECHANGED,
    SWP_NOOWNERZORDER, SWP_NOZORDER, SW_MAXIMIZE, SW_RESTORE, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WINDOWPLACEMENT, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_DROPFILES, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCLBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_SIZE, WM_TIMER,
    WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};

use crate::cache::ByteLruCache;
use crate::config::{load_config, save_config, AppConfig, ImageFitMode, ViewMode};
use crate::decoder::DecodedImage;
use crate::gif_player::StreamingGif;
use crate::navigation;
use crate::renderer::{
    ComicDrawSlice, D2dRenderer, HoveredButton, ImageModeDrawState, RenderFrame, SidebarRenderItem,
    TextureKey, UiLayout, SIDEBAR_ITEM_HEIGHT,
};
use crate::settings_dialog::show_settings_dialog;
use crate::win32_helpers::{
    copy_bgra_image_to_clipboard, copy_text_to_clipboard, d2d_color_from_hex, d2d_rgba,
    recycle_file, reveal_in_explorer, show_message_box, to_wide,
};
use crate::worker::{Priority, WorkerJob, WorkerPool, WorkerResult, WM_APP_WORKER_READY};

const DEFAULT_ASPECT_RATIO: f64 = 1.4;
/// 帧率无关指数平滑阻尼系数（数值越大跟手越快，12.0 在 60~240Hz 下兼具跟手与丝滑减速）
const SCROLL_SMOOTH_SPEED: f64 = 12.0;

// Win32 定时器 ID
const TIMER_TICK: usize = 1; // 惯性滚动 / 自动滚动 / GIF 推进 / Toast 自动隐藏
const TIMER_PREMEASURE: usize = 2; // 滚动停稳 220ms 后批量探测页高
const TIMER_WIDTH_DEBOUNCE: usize = 3; // Ctrl+滚轮缩放宽度 180ms 防抖保存与重解码
const TIMER_SIDEBAR_HIDE: usize = 4; // 全屏 300ms 自动隐藏顶栏与侧栏

// 右键菜单命令 ID
const CMD_REVEAL: u32 = 101;
const CMD_COPY_IMG: u32 = 102;
const CMD_COPY_PATH: u32 = 103;
const CMD_FIT_WINDOW: u32 = 104;
const CMD_FIT_WIDTH: u32 = 105;
const CMD_ACTUAL_SIZE: u32 = 106;
const CMD_ROTATE_LEFT: u32 = 107;
const CMD_ROTATE_RIGHT: u32 = 108;
const CMD_ROTATE_RESET: u32 = 109;
const CMD_DUAL_PAGE: u32 = 110;
const CMD_RTL: u32 = 111;
const CMD_AUTO_SCROLL: u32 = 112;
const CMD_JUMP_PAGE: u32 = 113;
const CMD_HELP: u32 = 114;

struct ComicPageInfo {
    path: PathBuf,
    height: f64,
    aspect_ratio: f64,
    measured: bool,
    measuring: bool,
    is_gif: bool,
    failed: bool,
}

struct SidebarEntry {
    path: PathBuf,
    name: String,
    count_text: String,
    is_current: bool,
}

pub struct App {
    hwnd: HWND,
    renderer: D2dRenderer,
    worker: WorkerPool,
    config: AppConfig,
    bg_color: D2D1_COLOR_F,
    layout: UiLayout,

    // 全屏与窗口状态
    is_fullscreen: bool,
    saved_placement: Option<WINDOWPLACEMENT>,
    sidebar_visible_fs: bool,
    topbar_visible_fs: bool,
    sidebar_hovering: bool,
    topbar_hovering: bool,

    // 目录与图片列表
    current_folder: Option<PathBuf>,
    sidebar_folder: Option<PathBuf>,
    selected_sidebar_path: Option<PathBuf>,
    sidebar_entries: Vec<SidebarEntry>,
    sidebar_scroll_y: f32,
    sidebar_hovered_idx: Option<usize>,
    image_files: Vec<PathBuf>,
    current_image_index: usize,
    current_image_count_shown: usize,

    // 漫画模式状态（全量轻量元数据 + 前缀和坐标 + 目标位置指数平滑滚动）
    comic_pages: Vec<ComicPageInfo>,
    comic_page_tops: Vec<f64>,
    comic_scroll_y: f64,
    comic_target_scroll_y: f64,
    last_sync_scroll_y: f64,
    last_comic_displayed_idx: Option<usize>,
    comic_display_width: f64,
    scroll_animating: bool,
    auto_scrolling: bool,
    last_anim_tick: Instant,
    premeasure_range: Option<(usize, usize)>,
    /// 滚动期间限流 GPU 纹理上传（每帧最多上传 1 张，避免突发 4 张同时上传造成单帧掉帧）
    pending_gpu_uploads: VecDeque<(TextureKey, Arc<DecodedImage>)>,

    // 图片模式状态
    image_temp_zoom: f64,
    base_fit_scale: f64,
    image_rotation: f64,
    pan_x: f64,
    pan_y: f64,
    image_panning: bool,
    image_drag_moved: bool,
    pan_start: (f32, f32),
    pan_last: (f32, f32),

    // CPU 解码 LRU 缓存（预算 512MB，Arc 零拷贝共享）与流式 GIF 播放器池
    cpu_cache: ByteLruCache<TextureKey, Arc<DecodedImage>>,
    inflight_decodes: HashSet<TextureKey>,
    gif_players: HashMap<PathBuf, StreamingGif>,

    // Epoch 防竞态令牌
    load_epoch: u64,
    sidebar_epoch: u64,

    // 交互与浮层状态
    hovered_btn: HoveredButton,
    top_page_text: String,
    title_text: String,
    status_text: String,
    toast_text: String,
    toast_expire: Option<Instant>,
    show_jump_overlay: bool,
    jump_input: String,
    jump_dragging_slider: bool,
    show_help_overlay: bool,
    tick_timer_active: bool,
}

impl App {
    pub fn new(hwnd: HWND, phys_w: u32, phys_h: u32, dpi: f32) -> windows::core::Result<Self> {
        let mut config = load_config();
        config.sanitize();
        let bg_color = d2d_color_from_hex(&config.background_color, d2d_rgba(26, 26, 26, 255));
        let renderer = D2dRenderer::new(hwnd, phys_w, phys_h, dpi)?;
        let worker = WorkerPool::new(hwnd);

        let dip_w = phys_w as f32 / (dpi / 96.0);
        let dip_h = phys_h as f32 / (dpi / 96.0);
        let layout = UiLayout::compute(dip_w, dip_h, config.start_fullscreen, config.mode);

        let mut app = Self {
            hwnd,
            renderer,
            worker,
            config,
            bg_color,
            layout,
            is_fullscreen: false,
            saved_placement: None,
            sidebar_visible_fs: false,
            topbar_visible_fs: false,
            sidebar_hovering: false,
            topbar_hovering: false,
            current_folder: None,
            sidebar_folder: None,
            selected_sidebar_path: None,
            sidebar_entries: Vec::new(),
            sidebar_scroll_y: 0.0,
            sidebar_hovered_idx: None,
            image_files: Vec::new(),
            current_image_index: 0,
            current_image_count_shown: 1,
            comic_pages: Vec::new(),
            comic_page_tops: Vec::new(),
            comic_scroll_y: 0.0,
            comic_target_scroll_y: 0.0,
            last_sync_scroll_y: f64::NAN,
            last_comic_displayed_idx: None,
            comic_display_width: 0.0,
            scroll_animating: false,
            auto_scrolling: false,
            last_anim_tick: Instant::now(),
            premeasure_range: None,
            pending_gpu_uploads: VecDeque::new(),
            image_temp_zoom: 1.0,
            base_fit_scale: 1.0,
            image_rotation: 0.0,
            pan_x: 0.0,
            pan_y: 0.0,
            image_panning: false,
            image_drag_moved: false,
            pan_start: (0.0, 0.0),
            pan_last: (0.0, 0.0),
            cpu_cache: ByteLruCache::new(512 * 1024 * 1024),
            inflight_decodes: HashSet::new(),
            gif_players: HashMap::new(),
            load_epoch: 1,
            sidebar_epoch: 1,
            hovered_btn: HoveredButton::None,
            top_page_text: String::new(),
            title_text: String::new(),
            status_text: String::new(),
            toast_text: String::new(),
            toast_expire: None,
            show_jump_overlay: false,
            jump_input: String::new(),
            jump_dragging_slider: false,
            show_help_overlay: false,
            tick_timer_active: false,
        };

        unsafe {
            DragAcceptFiles(hwnd, true);
            let dark: BOOL = true.into();
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const BOOL as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
            SetTimer(hwnd, TIMER_SIDEBAR_HIDE, 300, None);
        }

        if !app.config.start_fullscreen {
            app.recompute_layout();
        }

        Ok(app)
    }

    /// 窗口与 GWLP_USERDATA 绑定完成后调用：执行初始全屏切换与命令行目录/图片加载，
    /// 确保全屏 SetWindowPos 触发的 WM_SIZE 能正确同步 DXGI 交换链分辨率。
    pub fn on_attached(&mut self) {
        if self.config.start_fullscreen {
            self.enter_fullscreen();
        }

        if let Some(arg) = std::env::args_os().nth(1) {
            let path = PathBuf::from(arg);
            if path.is_dir() {
                self.open_folder_async(path, None, true, false, false);
                return;
            } else if path.is_file() {
                if !navigation::is_image_file(&path) {
                    self.show_status("不支持的文件格式");
                } else if let Some(folder) = path.parent().map(Path::to_path_buf) {
                    self.sidebar_folder = folder.parent().map(Path::to_path_buf);
                    self.selected_sidebar_path = Some(folder.clone());
                    self.request_sidebar_list();
                    self.open_folder_async(folder, Some(path), false, true, false);
                    return;
                }
            }
        }

        self.sidebar_folder = None;
        self.request_sidebar_list();
    }

    fn request_redraw(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    /// 是否需要进入硬件 VSync 连续帧循环（滚动或自动滚动期间 1:1 锁显示器刷新率，消除 WM_TIMER 15.6ms 抖动）。
    pub fn needs_vsync_loop(&self) -> bool {
        (self.config.mode == ViewMode::Comic && (self.scroll_animating || self.auto_scrolling))
            || !self.pending_gpu_uploads.is_empty()
    }

    /// 每 VSync 帧步进物理、限流上传 1 张纹理并直接 Present(1, 0) 呈现。
    pub fn step_vsync_frame(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last_anim_tick).as_secs_f64().clamp(0.0005, 0.05);
        self.last_anim_tick = now;

        // 1. 每帧最多上传 1 张待上传纹理到 GPU，避免多张大图同帧上传打断帧节奏
        if let Some((key, img)) = self.pending_gpu_uploads.pop_front() {
            if !self.renderer.has_gpu_texture(&key) {
                self.renderer.upload_texture(key, &img);
            }
        }

        // 2. 步进漫画平滑滚动与自动滚动
        let mut just_settled = false;
        if self.config.mode == ViewMode::Comic && (self.scroll_animating || self.auto_scrolling) {
            let max_s = self.comic_max_scroll();

            if self.auto_scrolling {
                let step = self.config.auto_scroll_speed * dt;
                self.comic_target_scroll_y = (self.comic_target_scroll_y + step).clamp(0.0, max_s);
                self.comic_scroll_y = (self.comic_scroll_y + step).clamp(0.0, max_s);
                if self.comic_scroll_y >= max_s - 0.5 {
                    self.auto_scrolling = false;
                }
            }

            if self.scroll_animating {
                self.comic_target_scroll_y = self.comic_target_scroll_y.clamp(0.0, max_s);
                let diff = self.comic_target_scroll_y - self.comic_scroll_y;
                if diff.abs() < 0.35 {
                    self.comic_scroll_y = self.comic_target_scroll_y;
                    self.scroll_animating = false;
                    just_settled = true;
                } else {
                    let alpha = 1.0 - (-dt * SCROLL_SMOOTH_SPEED).exp();
                    self.comic_scroll_y = (self.comic_scroll_y + diff * alpha).clamp(0.0, max_s);
                }
            }

            // 节流：每移动 >= 48px 或刚停稳时才同步预加载窗口，避免每帧分配和系统调用
            if just_settled
                || self.last_sync_scroll_y.is_nan()
                || (self.comic_scroll_y - self.last_sync_scroll_y).abs() >= 48.0
            {
                self.last_sync_scroll_y = self.comic_scroll_y;
                self.sync_comic_window();
            } else {
                let center = self.get_comic_current_index();
                if self.last_comic_displayed_idx != Some(center) {
                    self.update_comic_indicators(center);
                }
            }
        }

        // 3. 同步推进 GIF 与 Toast
        for gif in self.gif_players.values_mut() {
            let _ = gif.tick(now);
        }
        if let Some(exp) = self.toast_expire {
            if now >= exp {
                self.toast_expire = None;
                self.toast_text.clear();
            }
        }

        // 4. 直接渲染并通过 DXGI Present(1, 0) 与显示器 VBlank 精确同步；
        //    立刻 ValidateRect 避免残留脏区域触发多余 WM_PAINT 造成双次 Present(1) 卡顿。
        self.paint();
        unsafe {
            let _ = ValidateRect(self.hwnd, None);
        }
        self.update_tick_timer();
    }

    fn update_tick_timer(&mut self) {
        // 仅在非 VSync 滚动时，为动态 GIF 和全屏 Toast 开启低开销 16ms 辅助定时器
        let need_tick = !self.needs_vsync_loop()
            && (self.toast_expire.is_some()
                || self.gif_players.values().any(|g| g.is_animated));

        if need_tick && !self.tick_timer_active {
            unsafe {
                SetTimer(self.hwnd, TIMER_TICK, 16, None);
            }
            self.tick_timer_active = true;
        } else if !need_tick && self.tick_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_TICK);
            }
            self.tick_timer_active = false;
        }
    }

    fn next_load_epoch(&mut self) -> u64 {
        self.load_epoch = self.load_epoch.wrapping_add(1).max(1);
        self.worker.set_load_epoch(self.load_epoch);
        self.inflight_decodes.clear();
        self.pending_gpu_uploads.clear();
        self.scroll_animating = false;
        self.auto_scrolling = false;
        self.last_sync_scroll_y = f64::NAN;
        self.last_comic_displayed_idx = None;
        self.update_tick_timer();
        self.load_epoch
    }

    fn recompute_layout(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let scale = self.renderer.dpi_scale();
        let dip_w = (rc.right - rc.left).max(1) as f32 / scale;
        let dip_h = (rc.bottom - rc.top).max(1) as f32 / scale;
        self.layout = UiLayout::compute(dip_w, dip_h, self.is_fullscreen, self.config.mode);
    }

    // --- 全屏切换 ---

    fn enter_fullscreen(&mut self) {
        if self.is_fullscreen {
            return;
        }
        unsafe {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(self.hwnd, &mut wp).is_ok() {
                self.saved_placement = Some(wp);
            }

            let mon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let mr = mi.rcMonitor;

            SetWindowLongPtrW(
                self.hwnd,
                GWL_STYLE,
                (WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE).0 as isize,
            );
            let _ = SetWindowPos(
                self.hwnd,
                HWND::default(),
                mr.left,
                mr.top,
                mr.right - mr.left,
                mr.bottom - mr.top,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER,
            );
        }

        self.is_fullscreen = true;
        self.sidebar_visible_fs = false;
        self.topbar_visible_fs = false;
        self.sidebar_hovering = false;
        self.topbar_hovering = false;
        self.recompute_layout();
        self.on_viewport_changed();
        self.request_redraw();
    }

    fn exit_fullscreen(&mut self) {
        if !self.is_fullscreen {
            return;
        }
        unsafe {
            SetWindowLongPtrW(
                self.hwnd,
                GWL_STYLE,
                (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
            );
            if let Some(wp) = self.saved_placement {
                let _ = SetWindowPlacement(self.hwnd, &wp);
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOOWNERZORDER
                        | SWP_FRAMECHANGED
                        | SWP_NOZORDER
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
                );
            } else {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    100,
                    80,
                    1280,
                    820,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER,
                );
            }
        }

        self.is_fullscreen = false;
        self.recompute_layout();
        self.on_viewport_changed();
        self.request_redraw();
    }

    fn toggle_fullscreen(&mut self) {
        if self.is_fullscreen {
            self.exit_fullscreen();
        } else {
            self.enter_fullscreen();
        }
    }

    fn on_viewport_changed(&mut self) {
        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            self.resize_comic_display();
        } else if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            self.recompute_image_base_fit();
        }
    }

    // --- 目录与加载 ---

    fn open_folder_async(
        &mut self,
        folder: PathBuf,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
        ignore_if_empty: bool,
    ) {
        let epoch = if ignore_if_empty {
            // 侧栏单击先探测目标目录是否有图，若无图则保持当前阅读内容不被中断
            self.load_epoch
        } else {
            let e = self.next_load_epoch();
            self.current_folder = Some(folder.clone());
            self.update_sidebar_current_highlight();
            e
        };
        self.worker.submit(
            Priority::High,
            WorkerJob::ListFolderImages {
                epoch,
                folder,
                start_file,
                update_sidebar,
                select_in_sidebar,
                ignore_if_empty,
            },
        );
    }

    fn on_folder_images_loaded(
        &mut self,
        folder: PathBuf,
        mut images: Vec<PathBuf>,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
        ignore_if_empty: bool,
    ) {
        if images.is_empty() && ignore_if_empty {
            return;
        }
        if ignore_if_empty {
            self.next_load_epoch();
            self.current_folder = Some(folder.clone());
            self.update_sidebar_current_highlight();
        }

        let mut start_index = 0usize;
        if let Some(ref sf) = start_file {
            if let Some(idx) = images.iter().position(|p| navigation::paths_equal_ci(p, sf)) {
                if self.config.truncate_before_start_file && idx > 0 {
                    images = images.split_off(idx);
                    start_index = 0;
                } else {
                    start_index = idx;
                }
            }
        }

        self.image_files = images;
        self.current_image_index = start_index;
        self.gif_players.clear();
        self.comic_pages.clear();
        self.comic_page_tops.clear();
        self.comic_scroll_y = 0.0;
        self.comic_target_scroll_y = 0.0;
        self.last_sync_scroll_y = f64::NAN;
        self.last_comic_displayed_idx = None;
        self.title_text.clear();
        self.top_page_text.clear();

        if update_sidebar {
            self.sidebar_folder = Some(folder.clone());
            self.request_sidebar_list();
        } else if select_in_sidebar {
            self.selected_sidebar_path = Some(folder);
            self.scroll_sidebar_to_selected();
        }

        if self.image_files.is_empty() {
            self.status_text.clear();
            self.toast_expire = None;
            self.toast_text.clear();
            self.request_redraw();
            return;
        }

        match self.config.mode {
            ViewMode::Comic => self.init_comic_mode(start_index),
            ViewMode::Image => self.show_image(start_index),
        }
        self.request_redraw();
    }

    // --- 漫画模式核心逻辑 ---

    fn get_comic_display_width(&self) -> f64 {
        let w = (self.layout.content_rect.width() as f64).max(100.0);
        w * self.config.comic_width_ratio.clamp(0.1, 1.0)
    }

    fn get_comic_decode_width(&self, display_width: f64) -> u32 {
        let px = (display_width * self.renderer.dpi_scale().max(1.0) as f64).round() as u32;
        px.clamp(64, 2880)
    }

    fn init_comic_mode(&mut self, start_index: usize) {
        let display_w = self.get_comic_display_width();
        self.comic_display_width = display_w;
        let est_h = display_w * DEFAULT_ASPECT_RATIO;

        self.comic_pages = self
            .image_files
            .iter()
            .map(|p| ComicPageInfo {
                path: p.clone(),
                height: est_h,
                aspect_ratio: DEFAULT_ASPECT_RATIO,
                measured: false,
                measuring: false,
                is_gif: navigation::is_gif_path(p),
                failed: false,
            })
            .collect();

        self.rebuild_comic_tops(0);
        let idx = start_index.min(self.comic_pages.len().saturating_sub(1));
        self.comic_scroll_y = self.comic_page_tops.get(idx).copied().unwrap_or(0.0);
        self.comic_target_scroll_y = self.comic_scroll_y;
        self.last_sync_scroll_y = self.comic_scroll_y;
        self.update_comic_indicators(idx);
        self.sync_comic_window();
    }

    fn rebuild_comic_tops(&mut self, from: usize) {
        let n = self.comic_pages.len();
        if self.comic_page_tops.len() != n + 1 {
            self.comic_page_tops.resize(n + 1, 0.0);
        }
        if n == 0 {
            self.comic_page_tops[0] = 0.0;
            return;
        }
        let start = from.min(n);
        if start == 0 {
            self.comic_page_tops[0] = 0.0;
        }
        let gap = self.config.comic_page_gap.clamp(0.0, 40.0);
        for i in start..n {
            self.comic_page_tops[i + 1] = self.comic_page_tops[i] + self.comic_pages[i].height + gap;
        }
    }

    fn comic_total_height(&self) -> f64 {
        self.comic_page_tops.last().copied().unwrap_or(0.0)
    }

    fn comic_max_scroll(&self) -> f64 {
        (self.comic_total_height() - self.layout.content_rect.height() as f64).max(0.0)
    }

    fn comic_page_at_offset(&self, offset: f64) -> usize {
        let n = self.comic_pages.len();
        if n == 0 || offset <= 0.0 {
            return 0;
        }
        if offset >= self.comic_page_tops[n] {
            return n - 1;
        }
        let mut lo = 0usize;
        let mut hi = n - 1;
        while lo < hi {
            let mid = lo + ((hi - lo + 1) >> 1);
            if self.comic_page_tops[mid] <= offset {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    fn get_comic_current_index(&self) -> usize {
        if self.comic_pages.is_empty() {
            return 0;
        }
        let probe = self.comic_scroll_y + (self.layout.content_rect.height() as f64 * 0.35).min(220.0);
        self.comic_page_at_offset(probe)
    }

    fn scroll_comic_to_index(&mut self, index: usize) {
        if self.comic_pages.is_empty() {
            return;
        }
        let idx = index.min(self.comic_pages.len() - 1);
        self.scroll_animating = false;
        self.comic_scroll_y = self.comic_page_tops[idx].clamp(0.0, self.comic_max_scroll());
        self.comic_target_scroll_y = self.comic_scroll_y;
        self.last_sync_scroll_y = self.comic_scroll_y;
        self.update_comic_indicators(idx);
        self.sync_comic_window();
        self.update_tick_timer();
        self.request_redraw();
    }

    fn sync_comic_window(&mut self) {
        if self.comic_pages.is_empty() {
            return;
        }
        let vh = (self.layout.content_rect.height() as f64).max(400.0);
        let vis_first = self.comic_page_at_offset(self.comic_scroll_y);
        let vis_last = self.comic_page_at_offset(self.comic_scroll_y + vh);
        let center = self.get_comic_current_index();
        self.update_comic_indicators(center);

        let up = self.config.preload_up_count.clamp(0, 50) as usize;
        let down = self.config.preload_down_count.clamp(0, 50) as usize;
        let load_first = vis_first.saturating_sub(up);
        let load_last = (vis_last + down).min(self.comic_pages.len() - 1);

        let decode_w = self.get_comic_decode_width(self.comic_display_width.max(100.0));

        // 释放离屏 GIF 播放器（仅保留窗口内活跃 GIF，极大节省内存）
        let active_gif_paths: HashSet<PathBuf> = (load_first..=load_last)
            .filter_map(|i| {
                let p = &self.comic_pages[i];
                if p.is_gif {
                    Some(p.path.clone())
                } else {
                    None
                }
            })
            .collect();
        self.gif_players.retain(|k, _| active_gif_paths.contains(k));

        for i in load_first..=load_last {
            let is_visible = i >= vis_first && i <= vis_last;
            let page = &self.comic_pages[i];
            if page.failed {
                continue;
            }
            if page.is_gif {
                let path = page.path.clone();
                if !self.gif_players.contains_key(&path) {
                    if let Some(player) = StreamingGif::open(&path) {
                        let cw = player.canvas_w;
                        let ch = player.canvas_h;
                        self.gif_players.insert(path, player);
                        self.apply_measured_page_height(i, cw, ch);
                    } else {
                        self.comic_pages[i].failed = true;
                    }
                }
                continue;
            }

            let key = TextureKey {
                path: page.path.clone(),
                max_width: decode_w,
            };

            if self.renderer.has_gpu_texture(&key) {
                continue;
            }
            if let Some(cpu_img) = self.cpu_cache.get(&key).cloned() {
                self.apply_measured_page_height(i, cpu_img.orig_width, cpu_img.orig_height);
                if self.scroll_animating || self.auto_scrolling {
                    self.pending_gpu_uploads.push_back((key, cpu_img));
                } else {
                    self.renderer.upload_texture(key, &cpu_img);
                }
                continue;
            }
            if self.inflight_decodes.insert(key.clone()) {
                let prio = if is_visible {
                    Priority::High
                } else {
                    Priority::Normal
                };
                self.worker.submit(
                    prio,
                    WorkerJob::DecodeImage {
                        epoch: self.load_epoch,
                        page_index: i,
                        path: key.path,
                        max_width: decode_w,
                        for_image_mode: false,
                    },
                );
            }
        }

        // 安排附近未测量页的头尺寸探测（220ms 滚动防抖）
        let m_first = vis_first.saturating_sub(8);
        let m_last = (vis_last + 16).min(self.comic_pages.len() - 1);
        self.premeasure_range = Some((m_first, m_last));
        unsafe {
            SetTimer(self.hwnd, TIMER_PREMEASURE, 220, None);
        }
        self.update_tick_timer();
    }

    fn apply_measured_page_height(&mut self, page_index: usize, w: u32, h: u32) {
        if page_index >= self.comic_pages.len() || w == 0 || h == 0 {
            return;
        }
        let aspect = h as f64 / w as f64;
        let display_w = self.comic_display_width.max(100.0);
        let new_h = display_w * aspect;
        let old_h = self.comic_pages[page_index].height;

        let page = &mut self.comic_pages[page_index];
        page.aspect_ratio = aspect;
        page.measured = true;
        page.measuring = false;
        page.height = new_h;

        let delta = new_h - old_h;
        if delta.abs() < 0.5 {
            return;
        }

        let page_bottom_before = self.comic_page_tops[page_index] + old_h;
        let is_above_viewport =
            self.comic_scroll_y > 0.0 && page_bottom_before <= self.comic_scroll_y + 1.0;

        for k in (page_index + 1)..self.comic_page_tops.len() {
            self.comic_page_tops[k] += delta;
        }
        if is_above_viewport {
            self.comic_scroll_y = (self.comic_scroll_y + delta).max(0.0);
            self.comic_target_scroll_y = (self.comic_target_scroll_y + delta).max(0.0);
        }
    }

    fn run_premeasure_batch(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_PREMEASURE);
        }
        if self.config.mode != ViewMode::Comic || self.comic_pages.is_empty() {
            return;
        }
        let Some((first, last)) = self.premeasure_range else {
            return;
        };
        let end = last.min(self.comic_pages.len() - 1);
        for i in first..=end {
            let page = &mut self.comic_pages[i];
            if page.measured || page.measuring {
                continue;
            }
            page.measuring = true;
            self.worker.submit(
                Priority::Low,
                WorkerJob::MeasureHeader {
                    epoch: self.load_epoch,
                    page_index: i,
                    path: page.path.clone(),
                },
            );
        }
    }

    fn resize_comic_display(&mut self) {
        if self.comic_pages.is_empty() {
            return;
        }
        let cur_idx = self.get_comic_current_index();
        let new_w = self.get_comic_display_width();
        let old_w = self.comic_display_width;
        self.comic_display_width = new_w;
        let scale = if old_w > 0.0 { new_w / old_w } else { 1.0 };

        for page in &mut self.comic_pages {
            if page.measured && page.aspect_ratio > 0.0 {
                page.height = new_w * page.aspect_ratio;
            } else if old_w > 0.0 {
                page.height *= scale;
            } else {
                page.height = new_w * DEFAULT_ASPECT_RATIO;
            }
        }
        self.rebuild_comic_tops(0);
        self.comic_scroll_y = self
            .comic_page_tops
            .get(cur_idx)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, self.comic_max_scroll());
        self.comic_target_scroll_y = self.comic_scroll_y;
        self.last_sync_scroll_y = self.comic_scroll_y;
        self.sync_comic_window();
    }

    fn update_comic_indicators(&mut self, idx: usize) {
        if self.comic_pages.is_empty() {
            self.last_comic_displayed_idx = None;
            self.title_text.clear();
            self.top_page_text.clear();
            return;
        }
        let idx = idx.min(self.comic_pages.len() - 1);
        self.last_comic_displayed_idx = Some(idx);
        let name = navigation::display_name(&self.comic_pages[idx].path);
        let page_txt = format!("{}/{}", idx + 1, self.comic_pages.len());
        self.title_text = name.clone();
        self.top_page_text = page_txt.clone();
        self.status_text = format!("{page_txt}  {name}");
    }

    fn nudge_comic_scroll(&mut self, delta_px: f64) {
        if self.comic_pages.is_empty() {
            return;
        }
        let max_s = self.comic_max_scroll();
        if !self.scroll_animating {
            self.comic_target_scroll_y = self.comic_scroll_y;
            // 从静止启动首次滚动时预置约 8ms 初始时间步，避免第 1 帧 dt≈0 导致画面停顿 1 帧再动
            self.last_anim_tick = Instant::now() - Duration::from_millis(8);
        }
        self.comic_target_scroll_y = (self.comic_target_scroll_y + delta_px).clamp(0.0, max_s);
        self.scroll_animating = true;
        self.update_tick_timer();
    }

    fn is_at_comic_last_page(&self) -> bool {
        self.comic_pages.is_empty() || self.comic_scroll_y >= self.comic_max_scroll() - 5.0
    }

    fn is_at_comic_first_page(&self) -> bool {
        self.comic_pages.is_empty() || self.comic_scroll_y <= 5.0
    }

    // --- 图片模式核心逻辑（含后台 ±2 邻页预加载） ---

    fn get_image_decode_width(&self) -> u32 {
        let w = (self.layout.content_rect.width() as f64).max(400.0);
        let px = (w * self.renderer.dpi_scale().max(1.0) as f64 * 1.5).round() as u32;
        px.clamp(256, 3840)
    }

    fn active_image_paths(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        if self.image_files.is_empty() || self.current_image_index >= self.image_files.len() {
            return (None, None);
        }
        let use_dual =
            self.config.dual_page_mode && self.current_image_index + 1 < self.image_files.len();
        if use_dual {
            if self.config.right_to_left {
                (
                    Some(self.image_files[self.current_image_index + 1].clone()),
                    Some(self.image_files[self.current_image_index].clone()),
                )
            } else {
                (
                    Some(self.image_files[self.current_image_index].clone()),
                    Some(self.image_files[self.current_image_index + 1].clone()),
                )
            }
        } else {
            (Some(self.image_files[self.current_image_index].clone()), None)
        }
    }

    fn show_image(&mut self, index: usize) {
        if self.image_files.is_empty() {
            return;
        }
        let idx = index.min(self.image_files.len() - 1);
        self.current_image_index = idx;
        let use_dual = self.config.dual_page_mode && idx + 1 < self.image_files.len();
        self.current_image_count_shown = if use_dual { 2 } else { 1 };
        self.image_rotation = 0.0;
        self.image_temp_zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;

        self.update_image_indicators();

        let decode_w = self.get_image_decode_width();
        let (p1, p2) = self.active_image_paths();

        // 清理非当前页的 GIF 播放器
        self.gif_players.retain(|k, _| {
            p1.as_ref().map(|p| p == k).unwrap_or(false)
                || p2.as_ref().map(|p| p == k).unwrap_or(false)
        });

        if let Some(path) = p1 {
            self.ensure_image_loaded(idx, path, decode_w, Priority::High);
        }
        if let Some(path) = p2 {
            self.ensure_image_loaded(idx + 1, path, decode_w, Priority::High);
        }

        // 相比 WPF 版的重大体验升级：后台预加载前后 ±2 页进入 LRU 缓存，翻页瞬间呈现！
        let step = if self.config.dual_page_mode { 2 } else { 1 };
        for offset in [step as isize, (step * 2) as isize, -(step as isize)] {
            let target = idx as isize + offset;
            if target >= 0 && (target as usize) < self.image_files.len() {
                let ti = target as usize;
                let path = self.image_files[ti].clone();
                if !navigation::is_gif_path(&path) {
                    self.ensure_image_loaded(ti, path, decode_w, Priority::Normal);
                }
            }
        }

        self.recompute_image_base_fit();
        self.update_tick_timer();
        self.request_redraw();
    }

    fn ensure_image_loaded(
        &mut self,
        page_index: usize,
        path: PathBuf,
        decode_w: u32,
        prio: Priority,
    ) {
        if navigation::is_gif_path(&path) {
            if !self.gif_players.contains_key(&path) {
                if let Some(player) = StreamingGif::open(&path) {
                    self.gif_players.insert(path, player);
                }
            }
            return;
        }
        let key = TextureKey {
            path: path.clone(),
            max_width: decode_w,
        };
        if self.renderer.has_gpu_texture(&key) {
            return;
        }
        if let Some(img) = self.cpu_cache.get(&key).cloned() {
            if prio == Priority::High {
                self.renderer.upload_texture(key, &img);
            }
            return;
        }
        if self.inflight_decodes.insert(key) {
            self.worker.submit(
                prio,
                WorkerJob::DecodeImage {
                    epoch: self.load_epoch,
                    page_index,
                    path,
                    max_width: decode_w,
                    for_image_mode: true,
                },
            );
        }
    }

    fn update_image_indicators(&mut self) {
        if self.image_files.is_empty() || self.current_image_index >= self.image_files.len() {
            self.title_text.clear();
            self.top_page_text.clear();
            return;
        }
        let idx = self.current_image_index;
        let total = self.image_files.len();
        let (page_txt, title) = if self.current_image_count_shown == 2 && idx + 1 < total {
            let n1 = navigation::display_name(&self.image_files[idx]);
            let n2 = navigation::display_name(&self.image_files[idx + 1]);
            let t = if self.config.right_to_left {
                format!("{n2}  |  {n1}")
            } else {
                format!("{n1}  |  {n2}")
            };
            (format!("{}-{}/{}", idx + 1, idx + 2, total), t)
        } else {
            let n = navigation::display_name(&self.image_files[idx]);
            (format!("{}/{}", idx + 1, total), n)
        };
        self.top_page_text = page_txt.clone();
        self.title_text = title.clone();
        self.status_text = format!("{page_txt}  {title}");
    }

    fn lookup_orig_size(&self, path: &Path, decode_w: u32) -> Option<(u32, u32)> {
        if let Some(gif) = self.gif_players.get(path) {
            return Some((gif.canvas_w, gif.canvas_h));
        }
        let key = TextureKey {
            path: path.to_path_buf(),
            max_width: decode_w,
        };
        self.cpu_cache
            .peek(&key)
            .map(|img| (img.orig_width, img.orig_height))
    }

    fn recompute_image_base_fit(&mut self) {
        self.base_fit_scale = 1.0;
        if self.config.fit_mode == ImageFitMode::FitWindow {
            self.clamp_image_pan();
            return;
        }
        let view_w = self.layout.content_rect.width() as f64;
        let view_h = self.layout.content_rect.height() as f64;
        if view_w <= 1.0 || view_h <= 1.0 {
            return;
        }
        let decode_w = self.get_image_decode_width();
        let (p1, p2) = self.active_image_paths();
        let Some(p1) = p1 else { return };
        let Some((w1, h1)) = self.lookup_orig_size(&p1, decode_w) else {
            return;
        };

        let dpi_scale = self.renderer.dpi_scale().max(0.5) as f64;
        let mut nat_w = w1 as f64 / dpi_scale;
        let mut nat_h = h1 as f64 / dpi_scale;
        if let Some(p2) = p2 {
            if let Some((w2, h2)) = self.lookup_orig_size(&p2, decode_w) {
                nat_w += w2 as f64 / dpi_scale + 4.0;
                nat_h = nat_h.max(h2 as f64 / dpi_scale);
            }
        }
        if nat_w > 0.0 && nat_h > 0.0 {
            let fit_win = (view_w / nat_w).min(view_h / nat_h);
            if fit_win > 0.0 {
                match self.config.fit_mode {
                    ImageFitMode::FitWidth => {
                        let target = view_w / nat_w;
                        self.base_fit_scale = (target / fit_win).max(1.0);
                    }
                    ImageFitMode::ActualSize => {
                        self.base_fit_scale = 1.0 / fit_win;
                    }
                    ImageFitMode::FitWindow => {}
                }
            }
        }
        self.clamp_image_pan();
    }

    fn clamp_image_pan(&mut self) {
        let eff = self.base_fit_scale * self.image_temp_zoom;
        if eff <= 1.01 {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
            return;
        }
        let max_x = (self.layout.content_rect.width() as f64 * (eff - 1.0) * 0.5 + 40.0).max(0.0);
        let max_y = (self.layout.content_rect.height() as f64 * (eff - 1.0) * 0.5 + 40.0).max(0.0);
        self.pan_x = self.pan_x.clamp(-max_x, max_x);
        self.pan_y = self.pan_y.clamp(-max_y, max_y);
    }

    fn zoom_image_at_cursor(&mut self, factor: f64, cursor_dip: (f32, f32)) {
        let old_eff = self.base_fit_scale * self.image_temp_zoom;
        let mut new_temp = (self.image_temp_zoom * factor).clamp(0.2, 8.0);
        if (new_temp - 1.0).abs() < 0.03 {
            new_temp = 1.0;
        }
        self.image_temp_zoom = new_temp;
        let new_eff = self.base_fit_scale * self.image_temp_zoom;

        if old_eff > 0.0 && new_eff > 1.01 {
            let cx = self.layout.content_rect.left + self.layout.content_rect.width() * 0.5;
            let cy = self.layout.content_rect.top + self.layout.content_rect.height() * 0.5;
            let ox = (cursor_dip.0 - cx) as f64;
            let oy = (cursor_dip.1 - cy) as f64;
            let ratio = new_eff / old_eff;
            self.pan_x = ox - (ox - self.pan_x) * ratio;
            self.pan_y = oy - (oy - self.pan_y) * ratio;
        } else {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        }

        self.clamp_image_pan();
        self.show_status(&format!("缩放：{:.0}%", new_eff * 100.0));
        self.request_redraw();
    }

    // --- 通用导航与模式切换 ---

    fn toggle_mode(&mut self) {
        self.auto_scrolling = false;
        let idx = if self.config.mode == ViewMode::Comic {
            self.get_comic_current_index()
        } else {
            self.current_image_index
        };

        self.config.mode = if self.config.mode == ViewMode::Comic {
            ViewMode::Image
        } else {
            ViewMode::Comic
        };
        save_config(&mut self.config);
        self.recompute_layout();

        if !self.image_files.is_empty() {
            match self.config.mode {
                ViewMode::Comic => {
                    if self.comic_pages.len() != self.image_files.len() {
                        self.init_comic_mode(idx);
                    } else {
                        self.scroll_comic_to_index(idx);
                    }
                }
                ViewMode::Image => self.show_image(idx),
            }
        }
        self.request_redraw();
    }

    fn go_next(&mut self) {
        if self.image_files.is_empty() {
            return;
        }
        if self.config.mode == ViewMode::Comic {
            if self.is_at_comic_last_page() {
                self.request_sibling_folder(true);
            } else {
                let step = (self.layout.content_rect.height() as f64 * 0.95).max(300.0);
                self.nudge_comic_scroll(step);
            }
            return;
        }
        let step = if self.config.dual_page_mode {
            self.current_image_count_shown.max(1)
        } else {
            1
        };
        if self.current_image_index + step < self.image_files.len() {
            self.show_image(self.current_image_index + step);
        } else {
            self.request_sibling_folder(true);
        }
    }

    fn go_prev(&mut self) {
        if self.image_files.is_empty() {
            return;
        }
        if self.config.mode == ViewMode::Comic {
            if self.is_at_comic_first_page() {
                self.request_sibling_folder(false);
            } else {
                let step = (self.layout.content_rect.height() as f64 * 0.95).max(300.0);
                self.nudge_comic_scroll(-step);
            }
            return;
        }
        let step = if self.config.dual_page_mode { 2 } else { 1 };
        if self.current_image_index > 0 {
            self.show_image(self.current_image_index.saturating_sub(step));
        } else {
            self.request_sibling_folder(false);
        }
    }

    fn jump_to_page(&mut self, index: usize) {
        if self.image_files.is_empty() {
            return;
        }
        let idx = index.min(self.image_files.len() - 1);
        match self.config.mode {
            ViewMode::Comic => self.scroll_comic_to_index(idx),
            ViewMode::Image => self.show_image(idx),
        }
    }

    fn request_sibling_folder(&mut self, next: bool) {
        let Some(ref cur) = self.current_folder else {
            return;
        };
        self.worker.submit(
            Priority::High,
            WorkerJob::FindSiblingFolder {
                epoch: self.load_epoch,
                current_folder: cur.clone(),
                next,
            },
        );
    }

    fn delete_current_image(&mut self) {
        if self.config.mode != ViewMode::Image
            || self.image_files.is_empty()
            || self.current_image_index >= self.image_files.len()
        {
            return;
        }
        let path = self.image_files[self.current_image_index].clone();
        if !path.exists() {
            return;
        }

        if self.config.confirm_before_delete {
            let name = navigation::display_name(&path);
            let res = show_message_box(
                self.hwnd,
                "确认删除",
                &format!("确定将「{name}」移入回收站吗？"),
                MB_YESNO | MB_ICONQUESTION,
            );
            if res != IDYES {
                return;
            }
        }

        // 先释放 GIF 句柄（如有）
        self.gif_players.remove(&path);

        if !recycle_file(&path) {
            let name = navigation::display_name(&path);
            let res = show_message_box(
                self.hwnd,
                "无法移入回收站",
                &format!(
                    "无法将「{name}」移入回收站（可能位于无回收站的磁盘或网络路径）。\n是否永久删除该文件？（此操作不可撤销）"
                ),
                MB_YESNO | MB_ICONWARNING,
            );
            if res != IDYES {
                self.show_status("已取消删除");
                self.request_redraw();
                return;
            }
            if let Err(e) = fs::remove_file(&path) {
                self.show_status(&format!("删除失败：{e}"));
                self.request_redraw();
                return;
            }
        }

        self.image_files.remove(self.current_image_index);
        self.comic_pages.clear();
        self.comic_page_tops.clear();

        if self.image_files.is_empty() {
            self.title_text.clear();
            self.top_page_text.clear();
            self.status_text.clear();
            self.toast_expire = None;
            self.toast_text.clear();
            self.request_redraw();
            return;
        }
        if self.current_image_index >= self.image_files.len() {
            self.current_image_index = self.image_files.len() - 1;
        }
        self.show_image(self.current_image_index);
    }

    // --- 侧栏异步导航 ---

    fn request_sidebar_list(&mut self) {
        self.sidebar_epoch = self.sidebar_epoch.wrapping_add(1).max(1);
        self.worker.set_sidebar_epoch(self.sidebar_epoch);
        self.sidebar_scroll_y = 0.0;
        self.worker.submit(
            Priority::High,
            WorkerJob::ListSidebar {
                sidebar_epoch: self.sidebar_epoch,
                folder: self.sidebar_folder.clone(),
            },
        );
    }

    fn update_sidebar_current_highlight(&mut self) {
        for e in &mut self.sidebar_entries {
            e.is_current = self
                .current_folder
                .as_deref()
                .map(|c| navigation::paths_equal_ci(&e.path, c))
                .unwrap_or(false);
        }
    }

    fn scroll_sidebar_to_selected(&mut self) {
        let Some(ref sel) = self.selected_sidebar_path else {
            return;
        };
        if let Some(idx) = self
            .sidebar_entries
            .iter()
            .position(|e| navigation::paths_equal_ci(&e.path, sel))
        {
            let target_y = (idx as f32) * SIDEBAR_ITEM_HEIGHT;
            let list_h = self.layout.folder_list_rect.height().max(100.0);
            let max_s = (self.sidebar_entries.len() as f32 * SIDEBAR_ITEM_HEIGHT - list_h).max(0.0);
            if target_y < self.sidebar_scroll_y || target_y + SIDEBAR_ITEM_HEIGHT > self.sidebar_scroll_y + list_h {
                self.sidebar_scroll_y = (target_y - list_h * 0.35).clamp(0.0, max_s);
            }
        }
    }

    fn sidebar_go_up(&mut self) {
        let Some(child) = self.sidebar_folder.clone() else {
            return;
        };
        self.sidebar_folder = child.parent().map(Path::to_path_buf);
        self.selected_sidebar_path = Some(child);
        self.request_sidebar_list();
    }

    // --- 状态提示与浮层 ---

    fn show_status(&mut self, msg: &str) {
        self.status_text = msg.to_string();
        if self.is_fullscreen {
            self.toast_text = msg.to_string();
            self.toast_expire = Some(Instant::now() + Duration::from_millis(1600));
            self.update_tick_timer();
        }
    }

    fn toggle_jump_overlay(&mut self) {
        if self.image_files.is_empty() {
            return;
        }
        self.show_jump_overlay = !self.show_jump_overlay;
        if self.show_jump_overlay {
            let cur = if self.config.mode == ViewMode::Comic {
                self.get_comic_current_index()
            } else {
                self.current_image_index
            };
            self.jump_input = (cur + 1).to_string();
        }
        self.request_redraw();
    }

    fn commit_jump_input(&mut self) {
        let total = self.image_files.len();
        if let Ok(page) = self.jump_input.trim().parse::<usize>() {
            if page >= 1 && page <= total {
                self.show_jump_overlay = false;
                self.jump_to_page(page - 1);
                return;
            }
        }
        self.show_status(&format!("请输入 1 ~ {total} 之间的页码"));
        self.request_redraw();
    }

    fn open_settings(&mut self) {
        let old_bg = self.config.background_color.clone();
        let old_dual = self.config.dual_page_mode;
        let old_rtl = self.config.right_to_left;
        let old_fit = self.config.fit_mode;

        if !show_settings_dialog(self.hwnd, &mut self.config) {
            return;
        }
        save_config(&mut self.config);

        if !old_bg.eq_ignore_ascii_case(&self.config.background_color) {
            self.bg_color =
                d2d_color_from_hex(&self.config.background_color, d2d_rgba(26, 26, 26, 255));
        }

        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            self.rebuild_comic_tops(0);
            self.resize_comic_display();
        } else if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            if old_dual != self.config.dual_page_mode || old_rtl != self.config.right_to_left {
                self.show_image(self.current_image_index);
            } else if old_fit != self.config.fit_mode {
                self.image_temp_zoom = 1.0;
                self.pan_x = 0.0;
                self.pan_y = 0.0;
                self.recompute_image_base_fit();
            }
        }
        self.request_redraw();
    }

    fn active_image_path(&self) -> Option<PathBuf> {
        if self.image_files.is_empty() {
            return None;
        }
        let idx = if self.config.mode == ViewMode::Comic {
            self.get_comic_current_index()
        } else {
            self.current_image_index
        };
        self.image_files.get(idx).cloned()
    }

    fn open_context_menu(&mut self) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let Ok(fit_sub) = CreatePopupMenu() else {
                let _ = DestroyMenu(menu);
                return;
            };
            let Ok(rot_sub) = CreatePopupMenu() else {
                let _ = DestroyMenu(fit_sub);
                let _ = DestroyMenu(menu);
                return;
            };

            let append = |m, flags, id: usize, text: &str| {
                let w = to_wide(text);
                let _ = AppendMenuW(m, flags, id, PCWSTR(w.as_ptr()));
            };
            let chk = |b: bool| if b { MF_STRING | MF_CHECKED } else { MF_STRING | MF_UNCHECKED };

            append(menu, MF_STRING, CMD_REVEAL as usize, "在资源管理器中显示");
            append(menu, MF_STRING, CMD_COPY_IMG as usize, "复制图片到剪贴板");
            append(menu, MF_STRING, CMD_COPY_PATH as usize, "复制文件路径");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

            append(
                fit_sub,
                chk(self.config.fit_mode == ImageFitMode::FitWindow),
                CMD_FIT_WINDOW as usize,
                "适应窗口 (1)",
            );
            append(
                fit_sub,
                chk(self.config.fit_mode == ImageFitMode::FitWidth),
                CMD_FIT_WIDTH as usize,
                "适应宽度 (2)",
            );
            append(
                fit_sub,
                chk(self.config.fit_mode == ImageFitMode::ActualSize),
                CMD_ACTUAL_SIZE as usize,
                "1:1 原始大小 (3)",
            );
            append(
                menu,
                MF_POPUP,
                fit_sub.0 as usize,
                "视图适应（图片模式）",
            );

            append(rot_sub, MF_STRING, CMD_ROTATE_LEFT as usize, "向左旋转 90° (Q)");
            append(rot_sub, MF_STRING, CMD_ROTATE_RIGHT as usize, "向右旋转 90° (R)");
            append(rot_sub, MF_STRING, CMD_ROTATE_RESET as usize, "重置旋转 (0)");
            append(
                menu,
                MF_POPUP,
                rot_sub.0 as usize,
                "旋转图片（图片模式）",
            );

            append(
                menu,
                chk(self.config.dual_page_mode),
                CMD_DUAL_PAGE as usize,
                "双页并排模式 (D)",
            );
            append(
                menu,
                chk(self.config.right_to_left),
                CMD_RTL as usize,
                "日漫从右到左 (M)",
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append(
                menu,
                chk(self.auto_scrolling),
                CMD_AUTO_SCROLL as usize,
                "漫画自动滚动 (A)",
            );
            append(menu, MF_STRING, CMD_JUMP_PAGE as usize, "跳转到页码... (G)");
            append(menu, MF_STRING, CMD_HELP as usize, "快捷键说明 (F1)");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                self.hwnd,
                None,
            )
            .0 as u32;
            let _ = DestroyMenu(menu);

            self.handle_context_menu_command(cmd);
        }
    }

    fn handle_context_menu_command(&mut self, cmd: u32) {
        match cmd {
            CMD_REVEAL => {
                if let Some(p) = self.active_image_path().or_else(|| self.current_folder.clone()) {
                    if !reveal_in_explorer(&p) {
                        self.show_status("无法打开资源管理器");
                    }
                }
            }
            CMD_COPY_IMG => {
                if let Some(p) = self.active_image_path() {
                    self.worker.submit(Priority::High, WorkerJob::CopyFullImage { path: p });
                }
            }
            CMD_COPY_PATH => {
                if let Some(p) = self.active_image_path().or_else(|| self.current_folder.clone()) {
                    if copy_text_to_clipboard(self.hwnd, &p.to_string_lossy()) {
                        self.show_status("已复制文件路径");
                    } else {
                        self.show_status("复制路径失败");
                    }
                }
            }
            CMD_FIT_WINDOW => self.set_fit_mode(ImageFitMode::FitWindow),
            CMD_FIT_WIDTH => self.set_fit_mode(ImageFitMode::FitWidth),
            CMD_ACTUAL_SIZE => self.set_fit_mode(ImageFitMode::ActualSize),
            CMD_ROTATE_LEFT => self.rotate_image(-90.0),
            CMD_ROTATE_RIGHT => self.rotate_image(90.0),
            CMD_ROTATE_RESET => {
                self.image_rotation = 0.0;
                self.image_temp_zoom = 1.0;
                self.pan_x = 0.0;
                self.pan_y = 0.0;
                self.recompute_image_base_fit();
                self.show_status("已重置旋转与缩放");
            }
            CMD_DUAL_PAGE => self.toggle_dual_page(),
            CMD_RTL => self.toggle_rtl(),
            CMD_AUTO_SCROLL => {
                if self.config.mode == ViewMode::Comic {
                    self.toggle_auto_scroll();
                } else {
                    self.show_status("自动滚动仅在漫画模式下可用");
                }
            }
            CMD_JUMP_PAGE => self.toggle_jump_overlay(),
            CMD_HELP => {
                self.show_help_overlay = !self.show_help_overlay;
            }
            _ => return,
        }
        self.request_redraw();
    }

    fn set_fit_mode(&mut self, mode: ImageFitMode) {
        self.config.fit_mode = mode;
        save_config(&mut self.config);
        self.image_temp_zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.recompute_image_base_fit();
        let label = match mode {
            ImageFitMode::FitWidth => "适应宽度",
            ImageFitMode::ActualSize => "1:1 原始大小",
            ImageFitMode::FitWindow => "适应窗口",
        };
        self.show_status(&format!("视图：{label}"));
    }

    fn rotate_image(&mut self, delta: f64) {
        self.image_rotation = (self.image_rotation + delta).rem_euclid(360.0);
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.recompute_image_base_fit();
        self.show_status(&format!("旋转：{:.0}°", self.image_rotation));
    }

    fn toggle_dual_page(&mut self) {
        self.config.dual_page_mode = !self.config.dual_page_mode;
        save_config(&mut self.config);
        self.show_status(if self.config.dual_page_mode {
            "已开启双页并排"
        } else {
            "已切换为单页模式"
        });
        if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            self.show_image(self.current_image_index);
        }
    }

    fn toggle_rtl(&mut self) {
        self.config.right_to_left = !self.config.right_to_left;
        save_config(&mut self.config);
        self.show_status(if self.config.right_to_left {
            "双页顺序：日漫从右到左"
        } else {
            "双页顺序：从左到右"
        });
        if self.config.mode == ViewMode::Image
            && self.config.dual_page_mode
            && !self.image_files.is_empty()
        {
            self.show_image(self.current_image_index);
        }
    }

    fn toggle_auto_scroll(&mut self) {
        self.auto_scrolling = !self.auto_scrolling;
        if self.auto_scrolling {
            self.comic_target_scroll_y = self.comic_scroll_y;
            self.last_anim_tick = Instant::now();
            self.show_status(&format!(
                "自动滚动：开启（{:.0} px/s）",
                self.config.auto_scroll_speed
            ));
        } else {
            self.show_status("自动滚动：已停止");
        }
        self.update_tick_timer();
    }

    fn adjust_auto_scroll_speed(&mut self, delta: f64) {
        self.config.auto_scroll_speed = (self.config.auto_scroll_speed + delta).clamp(20.0, 3000.0);
        save_config(&mut self.config);
        self.show_status(&format!(
            "自动滚动速度：{:.0} px/s",
            self.config.auto_scroll_speed
        ));
    }

    // --- 后台任务回包处理 ---

    fn process_worker_results(&mut self) {
        let results = self.worker.drain_results();
        if results.is_empty() {
            return;
        }
        let mut need_redraw = false;

        for res in results {
            match res {
                WorkerResult::ImageDecoded {
                    epoch,
                    page_index,
                    path,
                    max_width,
                    for_image_mode,
                    image,
                } => {
                    let key = TextureKey {
                        path: path.clone(),
                        max_width,
                    };
                    self.inflight_decodes.remove(&key);

                    if epoch != self.load_epoch {
                        continue;
                    }
                    let Some(img) = image else {
                        if !for_image_mode && page_index < self.comic_pages.len() {
                            self.comic_pages[page_index].failed = true;
                        }
                        continue;
                    };

                    let orig_w = img.orig_width;
                    let orig_h = img.orig_height;
                    let bytes = img.byte_size();
                    self.cpu_cache.insert(key.clone(), Arc::clone(&img), bytes);

                    if !for_image_mode {
                        self.apply_measured_page_height(page_index, orig_w, orig_h);
                        if self.scroll_animating || self.auto_scrolling {
                            // 正在高速滚动时进入限流队列，由 VSync 循环每帧上传 1 张，防止卡顿
                            self.pending_gpu_uploads.push_back((key, img));
                        } else {
                            self.renderer.upload_texture(key, &img);
                            need_redraw = true;
                        }
                    } else {
                        // 仅当是当前正在显示的主图或副图时立即上传 GPU，预加载页留在 CPU LRU 即可
                        let (p1, p2) = self.active_image_paths();
                        let is_active = p1.as_deref() == Some(path.as_path())
                            || p2.as_deref() == Some(path.as_path());
                        if is_active {
                            self.renderer.upload_texture(key, &img);
                            self.recompute_image_base_fit();
                            need_redraw = true;
                        }
                    }
                }
                WorkerResult::HeaderMeasured {
                    epoch,
                    page_index,
                    size,
                } => {
                    if epoch != self.load_epoch || page_index >= self.comic_pages.len() {
                        continue;
                    }
                    if let Some((w, h)) = size {
                        self.apply_measured_page_height(page_index, w, h);
                        need_redraw = true;
                    } else {
                        self.comic_pages[page_index].measured = true;
                        self.comic_pages[page_index].measuring = false;
                    }
                }
                WorkerResult::SidebarListed {
                    sidebar_epoch,
                    folder,
                    dirs,
                } => {
                    if sidebar_epoch != self.sidebar_epoch {
                        continue;
                    }
                    self.sidebar_entries = dirs
                        .iter()
                        .map(|d| SidebarEntry {
                            path: d.clone(),
                            name: navigation::display_name(d),
                            count_text: String::new(),
                            is_current: self
                                .current_folder
                                .as_deref()
                                .map(|c| navigation::paths_equal_ci(d, c))
                                .unwrap_or(false),
                        })
                        .collect();
                    self.scroll_sidebar_to_selected();
                    need_redraw = true;

                    // 非磁盘根目录时，分批统计子文件夹内图片数（24 个/批）
                    if folder.is_some() && !dirs.is_empty() {
                        for (chunk_idx, chunk) in dirs.chunks(24).enumerate() {
                            self.worker.submit(
                                Priority::Low,
                                WorkerJob::CountSidebarBatch {
                                    sidebar_epoch,
                                    start_index: chunk_idx * 24,
                                    folders: chunk.to_vec(),
                                },
                            );
                        }
                    }
                }
                WorkerResult::SidebarCounts {
                    sidebar_epoch,
                    start_index,
                    counts,
                } => {
                    if sidebar_epoch != self.sidebar_epoch {
                        continue;
                    }
                    for (offset, cnt) in counts.into_iter().enumerate() {
                        if let Some(entry) = self.sidebar_entries.get_mut(start_index + offset) {
                            entry.count_text = if cnt > 0 {
                                cnt.to_string()
                            } else {
                                String::new()
                            };
                        }
                    }
                    need_redraw = true;
                }
                WorkerResult::FolderImagesListed {
                    epoch,
                    folder,
                    images,
                    start_file,
                    update_sidebar,
                    select_in_sidebar,
                    ignore_if_empty,
                } => {
                    if epoch != self.load_epoch {
                        continue;
                    }
                    self.on_folder_images_loaded(
                        folder,
                        images,
                        start_file,
                        update_sidebar,
                        select_in_sidebar,
                        ignore_if_empty,
                    );
                    need_redraw = true;
                }
                WorkerResult::SiblingFolderFound {
                    epoch,
                    next,
                    target,
                } => {
                    if epoch != self.load_epoch {
                        continue;
                    }
                    if let Some(folder) = target {
                        self.open_folder_async(folder, None, false, true, false);
                    } else {
                        self.show_status(if next {
                            "已是最后一个文件夹"
                        } else {
                            "已是第一个文件夹"
                        });
                        need_redraw = true;
                    }
                }
                WorkerResult::FullImageForClipboard { image } => {
                    if let Some(img) = image {
                        if copy_bgra_image_to_clipboard(
                            self.hwnd,
                            img.width,
                            img.height,
                            &img.premul_bgra,
                        ) {
                            self.show_status("已复制图片到剪贴板");
                        } else {
                            self.show_status("复制图片失败");
                        }
                    } else {
                        self.show_status("复制图片失败");
                    }
                    need_redraw = true;
                }
            }
        }

        if need_redraw {
            self.request_redraw();
        }
    }

    // --- 静止状态辅助定时器（流式 GIF / Toast 自动隐藏） ---

    fn on_anim_tick(&mut self) {
        let now = Instant::now();
        let mut need_redraw = false;

        for gif in self.gif_players.values_mut() {
            if gif.tick(now) {
                need_redraw = true;
            }
        }

        if let Some(exp) = self.toast_expire {
            if now >= exp {
                self.toast_expire = None;
                self.toast_text.clear();
                need_redraw = true;
            }
        }

        self.update_tick_timer();
        if need_redraw {
            self.request_redraw();
        }
    }

    // --- 渲染入口 ---

    fn paint(&mut self) {
        let show_top = !self.is_fullscreen || self.topbar_visible_fs;
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        let show_status = !self.is_fullscreen && !self.status_text.is_empty();
        let show_toast = self.is_fullscreen && self.toast_expire.is_some();

        let sidebar_title = self
            .sidebar_folder
            .as_deref()
            .map(navigation::display_name)
            .unwrap_or_else(|| "计算机".to_string());

        let sidebar_items: Vec<SidebarRenderItem<'_>> = self
            .sidebar_entries
            .iter()
            .enumerate()
            .map(|(idx, e)| SidebarRenderItem {
                name: &e.name,
                count_text: &e.count_text,
                is_current: e.is_current,
                is_selected: self
                    .selected_sidebar_path
                    .as_deref()
                    .map(|s| navigation::paths_equal_ci(&e.path, s))
                    .unwrap_or(false),
                is_hovered: self.sidebar_hovered_idx == Some(idx),
            })
            .collect();

        // 构建漫画模式当前可见切片
        let mut comic_slices: Vec<ComicDrawSlice<'_>> = Vec::new();
        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            let vh = self.layout.content_rect.height() as f64;
            let first = self.comic_page_at_offset(self.comic_scroll_y);
            let last = self.comic_page_at_offset(self.comic_scroll_y + vh);
            let decode_w = self.get_comic_decode_width(self.comic_display_width.max(100.0));
            let gap = self.config.comic_page_gap.clamp(0.0, 40.0);

            for i in first..=last {
                let page = &self.comic_pages[i];
                let y = (self.comic_page_tops[i] - self.comic_scroll_y + gap * 0.5) as f32;
                let gif_frame = if page.is_gif {
                    self.gif_players.get(&page.path).map(|g| &g.current_frame)
                } else {
                    None
                };
                comic_slices.push(ComicDrawSlice {
                    key: TextureKey {
                        path: page.path.clone(),
                        max_width: decode_w,
                    },
                    y_in_content: y,
                    display_w: self.comic_display_width as f32,
                    display_h: page.height as f32,
                    gif_frame,
                });
            }
        }

        // 构建图片模式快照
        let image_state = if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            let decode_w = self.get_image_decode_width();
            let (p1, p2) = self.active_image_paths();
            let primary_orig = p1.as_deref().and_then(|p| self.lookup_orig_size(p, decode_w));
            let secondary_orig = p2.as_deref().and_then(|p| self.lookup_orig_size(p, decode_w));
            let primary_gif = p1
                .as_deref()
                .and_then(|p| self.gif_players.get(p).map(|g| &g.current_frame));
            let secondary_gif = p2
                .as_deref()
                .and_then(|p| self.gif_players.get(p).map(|g| &g.current_frame));

            Some(ImageModeDrawState {
                primary_key: p1.map(|path| TextureKey {
                    path,
                    max_width: decode_w,
                }),
                primary_gif,
                primary_orig_size: primary_orig,
                secondary_key: p2.map(|path| TextureKey {
                    path,
                    max_width: decode_w,
                }),
                secondary_gif,
                secondary_orig_size: secondary_orig,
                dual_page: self.current_image_count_shown == 2,
                rotation_deg: self.image_rotation as f32,
                effective_scale: (self.base_fit_scale * self.image_temp_zoom) as f32,
                pan_x: self.pan_x as f32,
                pan_y: self.pan_y as f32,
            })
        } else {
            None
        };

        let jump_total = self.image_files.len().max(1);
        let cur_page = self
            .jump_input
            .trim()
            .parse::<usize>()
            .unwrap_or(1)
            .clamp(1, jump_total);
        let jump_ratio = if jump_total > 1 {
            (cur_page - 1) as f32 / (jump_total - 1) as f32
        } else {
            0.0
        };

        let is_moving = (self.config.mode == ViewMode::Comic
            && (self.scroll_animating || self.auto_scrolling))
            || self.image_panning;

        let frame = RenderFrame {
            layout: &self.layout,
            bg_color: self.bg_color,
            mode: self.config.mode,
            is_moving,
            comic_slices: &comic_slices,
            image_state,
            show_top_bar: show_top,
            top_page_text: &self.top_page_text,
            title_text: &self.title_text,
            hovered_btn: self.hovered_btn,
            show_sidebar: show_side,
            sidebar_title: &sidebar_title,
            sidebar_up_enabled: self.sidebar_folder.is_some(),
            sidebar_items: &sidebar_items,
            sidebar_scroll_y: self.sidebar_scroll_y,
            show_status_bar: show_status,
            status_text: &self.status_text,
            show_toast,
            toast_text: &self.toast_text,
            show_jump_overlay: self.show_jump_overlay,
            jump_input_text: &self.jump_input,
            jump_total_pages: self.image_files.len(),
            jump_slider_ratio: jump_ratio,
            show_help_overlay: self.show_help_overlay,
        };

        if self.renderer.render(&frame).is_err() {
            // GPU 设备丢失恢复（如驱动重置/休眠唤醒）
            if self.renderer.recreate_if_lost().is_ok() {
                self.renderer.clear_gpu_textures();
                let _ = self.renderer.render(&frame);
            }
        }
    }

    // --- 鼠标与键盘事件 ---

    fn client_pos_dip(&self, lparam: LPARAM) -> (f32, f32) {
        let x = (lparam.0 as i32 & 0xFFFF) as i16 as f32;
        let y = ((lparam.0 as i32 >> 16) & 0xFFFF) as i16 as f32;
        let scale = self.renderer.dpi_scale();
        (x / scale, y / scale)
    }

    fn is_ctrl_down() -> bool {
        unsafe { (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 }
    }

    fn is_shift_down() -> bool {
        unsafe { (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 }
    }

    fn on_mouse_move(&mut self, lparam: LPARAM) {
        let (x, y) = self.client_pos_dip(lparam);

        if self.jump_dragging_slider && self.show_jump_overlay {
            self.update_jump_slider_from_x(x);
            return;
        }

        if self.image_panning {
            let dx = (x - self.pan_last.0) as f64;
            let dy = (y - self.pan_last.1) as f64;
            if !self.image_drag_moved
                && ((x - self.pan_start.0).abs() > 4.0 || (y - self.pan_start.1).abs() > 4.0)
            {
                self.image_drag_moved = true;
            }
            self.pan_x += dx;
            self.pan_y += dy;
            self.clamp_image_pan();
            self.pan_last = (x, y);
            self.request_redraw();
            return;
        }

        // 全屏自动显示顶栏/侧栏
        if self.is_fullscreen {
            if x <= 40.0 {
                if !self.sidebar_visible_fs {
                    self.sidebar_visible_fs = true;
                    self.request_redraw();
                }
                self.sidebar_hovering = true;
            } else if x > 280.0 {
                self.sidebar_hovering = false;
            }

            if y <= 40.0 {
                if !self.topbar_visible_fs {
                    self.topbar_visible_fs = true;
                    self.request_redraw();
                }
                self.topbar_hovering = true;
            } else if y > 80.0 {
                self.topbar_hovering = false;
            }
        }

        let old_hover = self.hovered_btn;
        let old_sb_hover = self.sidebar_hovered_idx;
        self.hovered_btn = self.hit_test_button(x, y);
        self.sidebar_hovered_idx = self.hit_test_sidebar_index(x, y);
        if old_hover != self.hovered_btn || old_sb_hover != self.sidebar_hovered_idx {
            self.request_redraw();
        }
    }

    fn hit_test_button(&self, x: f32, y: f32) -> HoveredButton {
        let l = &self.layout;
        if self.show_help_overlay {
            return if l.help_close_rect.contains(x, y) {
                HoveredButton::HelpClose
            } else {
                HoveredButton::None
            };
        }
        if self.show_jump_overlay {
            if l.jump_go_rect.contains(x, y) {
                return HoveredButton::JumpGo;
            }
            if l.jump_close_rect.contains(x, y) {
                return HoveredButton::JumpClose;
            }
        }
        let show_top = !self.is_fullscreen || self.topbar_visible_fs;
        if show_top && l.top_bar_rect.contains(x, y) {
            if self.config.mode == ViewMode::Image && l.btn_delete_rect.contains(x, y) {
                return HoveredButton::Delete;
            }
            if l.btn_mode_rect.contains(x, y) {
                return HoveredButton::ToggleMode;
            }
            if l.btn_settings_rect.contains(x, y) {
                return HoveredButton::Settings;
            }
            if l.btn_help_rect.contains(x, y) {
                return HoveredButton::Help;
            }
        }
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        if show_side && l.btn_up_rect.contains(x, y) {
            return HoveredButton::SidebarUp;
        }
        HoveredButton::None
    }

    fn hit_test_sidebar_index(&self, x: f32, y: f32) -> Option<usize> {
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        if !show_side || !self.layout.folder_list_rect.contains(x, y) {
            return None;
        }
        let rel_y = y - self.layout.folder_list_rect.top + self.sidebar_scroll_y;
        if rel_y < 0.0 {
            return None;
        }
        let idx = (rel_y / SIDEBAR_ITEM_HEIGHT) as usize;
        if idx < self.sidebar_entries.len() {
            Some(idx)
        } else {
            None
        }
    }

    fn update_jump_slider_from_x(&mut self, x: f32) {
        let total = self.image_files.len();
        if total == 0 {
            return;
        }
        let r = self.layout.jump_slider_rect;
        let ratio = ((x - r.left) / r.width().max(1.0)).clamp(0.0, 1.0);
        let page = ((ratio * (total.saturating_sub(1)) as f32).round() as usize) + 1;
        self.jump_input = page.to_string();
        self.jump_to_page(page - 1);
    }

    fn on_lbutton_down(&mut self, lparam: LPARAM, is_double_click: bool) {
        let (x, y) = self.client_pos_dip(lparam);
        let l = self.layout;

        // 1. 帮助浮层
        if self.show_help_overlay {
            if l.help_close_rect.contains(x, y) || !l.help_card_rect.contains(x, y) {
                self.show_help_overlay = false;
                self.request_redraw();
            }
            return;
        }

        // 2. 快速跳转浮层
        if self.show_jump_overlay && l.jump_overlay_rect.contains(x, y) {
            if l.jump_go_rect.contains(x, y) {
                self.commit_jump_input();
            } else if l.jump_close_rect.contains(x, y) {
                self.show_jump_overlay = false;
                self.request_redraw();
            } else if l.jump_slider_rect.contains(x, y) {
                self.jump_dragging_slider = true;
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.update_jump_slider_from_x(x);
            }
            return;
        }

        // 3. 顶栏交互
        let show_top = !self.is_fullscreen || self.topbar_visible_fs;
        if show_top && l.top_bar_rect.contains(x, y) {
            if l.top_page_rect.contains(x, y) {
                self.toggle_jump_overlay();
                return;
            }
            if self.config.mode == ViewMode::Image && l.btn_delete_rect.contains(x, y) {
                self.delete_current_image();
                return;
            }
            if l.btn_mode_rect.contains(x, y) {
                self.toggle_mode();
                return;
            }
            if l.btn_settings_rect.contains(x, y) {
                self.open_settings();
                return;
            }
            if l.btn_help_rect.contains(x, y) {
                self.show_help_overlay = !self.show_help_overlay;
                self.request_redraw();
                return;
            }
            if !self.is_fullscreen {
                unsafe {
                    if is_double_click {
                        let zoomed = IsZoomed(self.hwnd).as_bool();
                        let _ = ShowWindow(self.hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
                    } else {
                        let _ = ReleaseCapture();
                        SendMessageW(
                            self.hwnd,
                            WM_NCLBUTTONDOWN,
                            WPARAM(HTCAPTION as usize),
                            LPARAM(0),
                        );
                    }
                }
            }
            return;
        }

        // 4. 侧栏交互
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        if show_side && l.sidebar_rect.contains(x, y) {
            if l.btn_up_rect.contains(x, y) {
                self.sidebar_go_up();
                return;
            }
            if let Some(idx) = self.hit_test_sidebar_index(x, y) {
                let path = self.sidebar_entries[idx].path.clone();
                if is_double_click {
                    self.selected_sidebar_path = None;
                    self.sidebar_folder = Some(path);
                    self.request_sidebar_list();
                } else {
                    self.selected_sidebar_path = Some(path.clone());
                    self.open_folder_async(path, None, false, false, true);
                    self.request_redraw();
                }
            }
            return;
        }

        // 5. 状态栏点击打开快速跳转
        if !self.is_fullscreen && l.status_bar_rect.contains(x, y) {
            self.toggle_jump_overlay();
            return;
        }

        // 6. 阅读区：图片模式放大后左键拖动平移，否则翻下一页
        let eff = self.base_fit_scale * self.image_temp_zoom;
        if self.config.mode == ViewMode::Image && eff > 1.02 {
            self.image_panning = true;
            self.image_drag_moved = false;
            self.pan_start = (x, y);
            self.pan_last = (x, y);
            unsafe {
                SetCapture(self.hwnd);
            }
            return;
        }

        self.go_next();
    }

    fn on_lbutton_up(&mut self) {
        if self.jump_dragging_slider {
            self.jump_dragging_slider = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            return;
        }
        if self.image_panning {
            let clicked = !self.image_drag_moved;
            self.image_panning = false;
            self.image_drag_moved = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            if clicked {
                self.go_next();
            } else {
                // 停止拖动后重绘一次高质量三次插值帧
                self.request_redraw();
            }
        }
    }

    fn on_rbutton_down(&mut self, lparam: LPARAM) {
        let (x, y) = self.client_pos_dip(lparam);
        let l = self.layout;
        let show_top = !self.is_fullscreen || self.topbar_visible_fs;
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        if (show_top && l.top_bar_rect.contains(x, y))
            || (show_side && l.sidebar_rect.contains(x, y))
            || self.show_help_overlay
        {
            return;
        }

        if self.config.mode == ViewMode::Comic || Self::is_shift_down() {
            self.open_context_menu();
        } else {
            self.go_prev();
        }
    }

    fn on_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let delta = ((wparam.0 >> 16) as i16) as f64;
        // WM_MOUSEWHEEL 的 lparam 是屏幕坐标，转换为客户端 DIP
        let mut pt = POINT {
            x: (lparam.0 as i32 & 0xFFFF) as i16 as i32,
            y: ((lparam.0 as i32 >> 16) & 0xFFFF) as i16 as i32,
        };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let scale = self.renderer.dpi_scale();
        let (x, y) = (pt.x as f32 / scale, pt.y as f32 / scale);

        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        if show_side && self.layout.sidebar_rect.contains(x, y) {
            let list_h = self.layout.folder_list_rect.height().max(100.0);
            let max_s = (self.sidebar_entries.len() as f32 * SIDEBAR_ITEM_HEIGHT - list_h).max(0.0);
            self.sidebar_scroll_y =
                (self.sidebar_scroll_y - (delta as f32 / 120.0) * 90.0).clamp(0.0, max_s);
            self.request_redraw();
            return;
        }

        if Self::is_ctrl_down() {
            if self.config.mode == ViewMode::Comic {
                let d = if delta > 0.0 { 0.05 } else { -0.05 };
                self.config.comic_width_ratio =
                    (self.config.comic_width_ratio + d).clamp(0.1, 1.0);
                self.show_status(&format!(
                    "宽度比例：{:.0}%",
                    self.config.comic_width_ratio * 100.0
                ));
                if !self.comic_pages.is_empty() {
                    self.resize_comic_display();
                }
                unsafe {
                    SetTimer(self.hwnd, TIMER_WIDTH_DEBOUNCE, 180, None);
                }
                self.request_redraw();
            } else {
                let factor = if delta > 0.0 { 1.15 } else { 1.0 / 1.15 };
                self.zoom_image_at_cursor(factor, (x, y));
            }
            return;
        }

        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            let step = if self.config.scroll_step_pixels > 0.0 {
                self.config.scroll_step_pixels
            } else {
                300.0
            };
            let lines = delta / 120.0;
            self.nudge_comic_scroll(-step * lines);
        }
    }

    fn on_key_down(&mut self, vk: u16) {
        if self.show_jump_overlay {
            if vk == VK_ESCAPE.0 {
                self.show_jump_overlay = false;
                self.request_redraw();
            } else if vk == VK_RETURN.0 {
                self.commit_jump_input();
            } else if vk == VK_BACK.0 {
                self.jump_input.pop();
                self.request_redraw();
            }
            return;
        }

        if vk == VK_F1.0 {
            self.show_help_overlay = !self.show_help_overlay;
            self.request_redraw();
            return;
        }

        if vk == VK_ESCAPE.0 {
            if self.show_help_overlay {
                self.show_help_overlay = false;
            } else if self.auto_scrolling {
                self.auto_scrolling = false;
                self.show_status("自动滚动：已停止");
                self.update_tick_timer();
            } else if self.is_fullscreen {
                self.exit_fullscreen();
            }
            self.request_redraw();
            return;
        }

        if self.show_help_overlay {
            return;
        }

        match vk {
            x if x == VK_F11.0 => self.toggle_fullscreen(),
            x if x == VK_LEFT.0 || x == VK_PRIOR.0 || x == b'W' as u16 => self.go_prev(),
            x if x == VK_RIGHT.0 || x == VK_NEXT.0 || x == b'S' as u16 || x == VK_RETURN.0 => {
                self.go_next()
            }
            x if x == VK_UP.0 => {
                if self.config.mode == ViewMode::Comic {
                    self.nudge_comic_scroll(-self.config.scroll_step_pixels);
                } else {
                    self.go_prev();
                }
            }
            x if x == VK_DOWN.0 => {
                if self.config.mode == ViewMode::Comic {
                    self.nudge_comic_scroll(self.config.scroll_step_pixels);
                } else {
                    self.go_next();
                }
            }
            x if x == VK_SPACE.0 => {
                if Self::is_shift_down() {
                    self.go_prev();
                } else {
                    self.go_next();
                }
            }
            x if x == VK_HOME.0 => self.jump_to_page(0),
            x if x == VK_END.0 => {
                if !self.image_files.is_empty() {
                    self.jump_to_page(self.image_files.len() - 1);
                }
            }
            x if x == b'G' as u16 => self.toggle_jump_overlay(),
            x if x == b'A' as u16 && self.config.mode == ViewMode::Comic => {
                self.toggle_auto_scroll();
                self.request_redraw();
            }
            x if (x == VK_OEM_PLUS.0 || x == VK_ADD.0) && self.config.mode == ViewMode::Comic => {
                self.adjust_auto_scroll_speed(40.0);
                self.request_redraw();
            }
            x if (x == VK_OEM_MINUS.0 || x == VK_SUBTRACT.0)
                && self.config.mode == ViewMode::Comic =>
            {
                self.adjust_auto_scroll_speed(-40.0);
                self.request_redraw();
            }
            x if (x == b'1' as u16 || x == VK_NUMPAD1.0) && self.config.mode == ViewMode::Image => {
                self.set_fit_mode(ImageFitMode::FitWindow);
                self.request_redraw();
            }
            x if (x == b'2' as u16 || x == VK_NUMPAD2.0) && self.config.mode == ViewMode::Image => {
                self.set_fit_mode(ImageFitMode::FitWidth);
                self.request_redraw();
            }
            x if (x == b'3' as u16 || x == VK_NUMPAD3.0) && self.config.mode == ViewMode::Image => {
                self.set_fit_mode(ImageFitMode::ActualSize);
                self.request_redraw();
            }
            x if (x == b'Q' as u16 || x == VK_OEM_4.0) && self.config.mode == ViewMode::Image => {
                self.rotate_image(-90.0);
                self.request_redraw();
            }
            x if (x == b'R' as u16 || x == VK_OEM_6.0) && self.config.mode == ViewMode::Image => {
                self.rotate_image(90.0);
                self.request_redraw();
            }
            x if (x == b'0' as u16 || x == VK_NUMPAD0.0) && self.config.mode == ViewMode::Image => {
                self.image_rotation = 0.0;
                self.image_temp_zoom = 1.0;
                self.pan_x = 0.0;
                self.pan_y = 0.0;
                self.recompute_image_base_fit();
                self.show_status("已重置旋转与缩放");
                self.request_redraw();
            }
            x if x == b'D' as u16 && self.config.mode == ViewMode::Image => {
                self.toggle_dual_page();
                self.request_redraw();
            }
            x if x == b'M' as u16 && self.config.mode == ViewMode::Image => {
                self.toggle_rtl();
                self.request_redraw();
            }
            x if x == VK_DELETE.0 && self.config.mode == ViewMode::Image => {
                self.delete_current_image();
            }
            _ => {}
        }
    }

    fn on_char(&mut self, ch: u32) {
        if !self.show_jump_overlay {
            return;
        }
        if let Some(c) = char::from_u32(ch) {
            if c.is_ascii_digit() && self.jump_input.len() < 7 {
                self.jump_input.push(c);
                self.request_redraw();
            }
        }
    }

    fn on_drop_files(&mut self, hdrop: HDROP) {
        unsafe {
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            if count > 0 {
                let len = DragQueryFileW(hdrop, 0, None) as usize;
                let mut buf = vec![0u16; len + 1];
                let _ = DragQueryFileW(hdrop, 0, Some(&mut buf));
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
                if path.is_dir() {
                    self.open_folder_async(path, None, true, false, false);
                } else if path.is_file() {
                    if !navigation::is_image_file(&path) {
                        self.show_status("不支持的文件格式");
                        self.request_redraw();
                    } else if let Some(dir) = path.parent().map(Path::to_path_buf) {
                        self.open_folder_async(dir, Some(path), true, false, false);
                    }
                }
            }
            DragFinish(hdrop);
        }
    }

    fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_TICK => self.on_anim_tick(),
            TIMER_PREMEASURE => self.run_premeasure_batch(),
            TIMER_WIDTH_DEBOUNCE => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_WIDTH_DEBOUNCE);
                }
                save_config(&mut self.config);
                if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
                    self.sync_comic_window();
                    self.request_redraw();
                }
            }
            TIMER_SIDEBAR_HIDE => {
                if !self.is_fullscreen {
                    return;
                }
                let mut changed = false;
                if !self.sidebar_hovering && self.sidebar_visible_fs {
                    self.sidebar_visible_fs = false;
                    changed = true;
                }
                if !self.topbar_hovering && self.topbar_visible_fs {
                    self.topbar_visible_fs = false;
                    changed = true;
                }
                if changed {
                    self.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn on_resize(&mut self, phys_w: u32, phys_h: u32) {
        if phys_w == 0 || phys_h == 0 {
            return;
        }
        let _ = self.renderer.resize(phys_w, phys_h);
        self.recompute_layout();
        self.on_viewport_changed();
        self.request_redraw();
    }

    fn on_dpi_changed(&mut self, new_dpi: f32, suggested_rect: *const RECT) {
        self.renderer.set_dpi(new_dpi);
        if !suggested_rect.is_null() {
            unsafe {
                let r = *suggested_rect;
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOOWNERZORDER,
                );
            }
        }
        self.recompute_layout();
        self.on_viewport_changed();
        self.request_redraw();
    }
}

/// 主窗口 Win32 消息分发过程。
pub unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            app.paint();
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_SIZE => {
            let w = (lparam.0 & 0xFFFF) as u32;
            let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
            app.on_resize(w, h);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as f32;
            app.on_dpi_changed(new_dpi, lparam.0 as *const RECT);
            LRESULT(0)
        }
        WM_APP_WORKER_READY => {
            app.process_worker_results();
            LRESULT(0)
        }
        WM_TIMER => {
            app.on_timer(wparam.0);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            app.on_mouse_move(lparam);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            app.on_lbutton_down(lparam, false);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            app.on_lbutton_down(lparam, true);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            app.on_lbutton_up();
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            app.on_rbutton_down(lparam);
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            app.on_mouse_wheel(wparam, lparam);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            app.on_key_down((wparam.0 & 0xFFFF) as u16);
            LRESULT(0)
        }
        WM_CHAR => {
            app.on_char(wparam.0 as u32);
            LRESULT(0)
        }
        WM_DROPFILES => {
            app.on_drop_files(HDROP(wparam.0 as *mut c_void));
            LRESULT(0)
        }
        WM_CLOSE => {
            save_config(&mut app.config);
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
