use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{c_void, OsString};
use std::fs;
use std::os::windows::ffi::OsStringExt;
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
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ADD,
    VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F11, VK_HOME, VK_LEFT,
    VK_MENU, VK_NEXT, VK_NUMPAD0, VK_NUMPAD1, VK_NUMPAD2, VK_NUMPAD3, VK_OEM_4, VK_OEM_6,
    VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_SUBTRACT,
    VK_UP,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DefWindowProcW, DestroyMenu, DestroyWindow, GetClientRect,
    GetCursorPos, GetWindowLongPtrW, GetWindowPlacement, IsZoomed, KillTimer, PostQuitMessage,
    SendMessageW, SetTimer, SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow,
    TrackPopupMenu, GWL_STYLE, GWLP_USERDATA, HTCAPTION, IDYES, MB_ICONQUESTION, MB_ICONWARNING,
    MB_YESNO, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, SWP_FRAMECHANGED,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_MAXIMIZE, SW_RESTORE,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOWPLACEMENT, WM_CAPTURECHANGED, WM_CHAR,
    WM_CLOSE, WM_DPICHANGED, WM_DROPFILES, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY,
    WM_NCLBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_SIZE, WM_TIMER, WS_MINIMIZEBOX,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};

use crate::cache::ByteLruCache;
use crate::config::{load_config, save_config, AppConfig, ImageFitMode, ViewMode};
use crate::decoder::DecodedImage;
use crate::gif_player::StreamingGif;
use crate::navigation;
use crate::renderer::{
    ComicDrawSlice, D2dRenderer, GifFrameRef, HoveredButton, ImageModeDrawState, PresentOutcome,
    RenderFrame, SidebarRenderItem, TextureKey, UiLayout, SIDEBAR_ITEM_HEIGHT, SIDEBAR_WIDTH,
};
use crate::settings_dialog::show_settings_dialog;
use crate::win32_helpers::{
    copy_bgra_image_to_clipboard, copy_text_to_clipboard, d2d_color_from_hex, d2d_rgba,
    normalize_abs_path, recycle_file, reveal_in_explorer, show_message_box, to_wide,
};
use crate::worker::{Priority, WorkerJob, WorkerPool, WorkerResult, WM_APP_WORKER_READY};

const DEFAULT_ASPECT_RATIO: f64 = 1.4;
/// 帧率无关指数平滑阻尼系数（60~240Hz 下兼具跟手与丝滑减速）
const SCROLL_SMOOTH_SPEED: f64 = 12.0;

// Win32 定时器 ID
const TIMER_TICK: usize = 1; // 静止期流式 GIF / Toast 自动隐藏
const TIMER_PREMEASURE: usize = 2; // 滚动停稳 220ms 后批量探测页高
const TIMER_WIDTH_DEBOUNCE: usize = 3; // Ctrl+滚轮/缩放窗口 180ms 防抖保存与重解码
const TIMER_SIDEBAR_HIDE: usize = 4; // 全屏顶栏/侧栏自动隐藏（仅显示时启用）
const TIMER_OCCLUSION_CHECK: usize = 5; // 遮挡/锁屏恢复探测（250ms）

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

/// 延迟到释放 `RefCell<App>` 借用之后执行的模态/同步 Win32 动作，彻底杜绝窗口过程重入 `&mut App` UB。
#[derive(Debug, Clone)]
enum DeferredAction {
    OpenSettings,
    OpenContextMenu,
    DeleteCurrentImage,
    SetFullscreen(bool),
    ToggleMaximize,
    StartTitlebarDrag,
    ApplyDpiRect(RECT),
}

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
    is_selected: bool,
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
    sidebar_hide_timer_active: bool,
    mouse_tracked: bool,
    is_occluded: bool,
    occlusion_timer_active: bool,

    // 延迟模态/同步窗口操作队列（始终在 RefCell 借用之外执行）
    deferred_actions: VecDeque<DeferredAction>,

    // 目录与图片列表
    current_folder: Option<PathBuf>,
    sidebar_folder: Option<PathBuf>,
    selected_sidebar_path: Option<PathBuf>,
    sidebar_entries: Vec<SidebarEntry>,
    sidebar_title_cached: String,
    sidebar_scroll_y: f32,
    sidebar_hovered_idx: Option<usize>,
    image_files: Vec<PathBuf>,
    current_image_index: usize,
    current_image_count_shown: usize,

    // 漫画模式状态（布局宽度与纹理缓存宽度解耦，防 Ctrl+滚轮/缩放闪烁和解码风暴）
    comic_pages: Vec<ComicPageInfo>,
    comic_page_tops: Vec<f64>,
    comic_scroll_y: f64,
    comic_target_scroll_y: f64,
    last_sync_scroll_y: f64,
    last_comic_displayed_idx: Option<usize>,
    comic_display_width: f64,
    comic_decode_width: u32,
    scroll_animating: bool,
    auto_scrolling: bool,
    last_anim_tick: Instant,
    premeasure_range: Option<(usize, usize)>,
    pending_gpu_uploads: VecDeque<(TextureKey, Arc<DecodedImage>)>,
    pending_gpu_keys: HashSet<TextureKey>,

    // 图片模式状态（记录各槽位最近就绪的纹理键，改窗/全屏切换不闪空白）
    image_temp_zoom: f64,
    base_fit_scale: f64,
    image_rotation: f64,
    pan_x: f64,
    pan_y: f64,
    image_panning: bool,
    image_drag_moved: bool,
    pan_start: (f32, f32),
    pan_last: (f32, f32),
    active_primary_ready: Option<TextureKey>,
    active_secondary_ready: Option<TextureKey>,

    // CPU 解码 LRU 缓存（512MB，Arc 零拷贝）与异步流式 GIF 播放器池
    cpu_cache: ByteLruCache<TextureKey, Arc<DecodedImage>>,
    inflight_decodes: HashSet<TextureKey>,
    inflight_gifs: HashSet<PathBuf>,
    gif_players: HashMap<PathBuf, StreamingGif>,

    // Epoch 防竞态令牌
    load_epoch: u64,
    sidebar_epoch: u64,
    probe_epoch: u64,
    copy_image_seq: u64,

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
        let layout = UiLayout::compute(
            dip_w,
            dip_h,
            config.start_fullscreen,
            config.mode,
            !config.start_fullscreen,
        );

        let app = Self {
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
            sidebar_hide_timer_active: false,
            mouse_tracked: false,
            is_occluded: false,
            occlusion_timer_active: false,
            deferred_actions: VecDeque::new(),
            current_folder: None,
            sidebar_folder: None,
            selected_sidebar_path: None,
            sidebar_entries: Vec::new(),
            sidebar_title_cached: "计算机".to_string(),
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
            comic_decode_width: 0,
            scroll_animating: false,
            auto_scrolling: false,
            last_anim_tick: Instant::now(),
            premeasure_range: None,
            pending_gpu_uploads: VecDeque::new(),
            pending_gpu_keys: HashSet::new(),
            image_temp_zoom: 1.0,
            base_fit_scale: 1.0,
            image_rotation: 0.0,
            pan_x: 0.0,
            pan_y: 0.0,
            image_panning: false,
            image_drag_moved: false,
            pan_start: (0.0, 0.0),
            pan_last: (0.0, 0.0),
            active_primary_ready: None,
            active_secondary_ready: None,
            cpu_cache: ByteLruCache::new(512 * 1024 * 1024),
            inflight_decodes: HashSet::new(),
            inflight_gifs: HashSet::new(),
            gif_players: HashMap::new(),
            load_epoch: 1,
            sidebar_epoch: 1,
            probe_epoch: 1,
            copy_image_seq: 0,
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
        }

        Ok(app)
    }

    pub fn wants_start_fullscreen(&self) -> bool {
        self.config.start_fullscreen
    }

    /// 窗口与 `GWLP_USERDATA` 绑定完成后调用：处理命令行参数或加载默认盘符列表。
    pub fn on_attached(&mut self) {
        self.recompute_layout();

        if let Some(arg) = std::env::args_os().nth(1) {
            let path = normalize_abs_path(Path::new(&arg));
            if path.is_dir() {
                self.open_folder_async(path, None, true, false, false);
                return;
            } else if path.is_file() {
                if !navigation::is_image_file(&path) {
                    self.show_status("不支持的文件格式");
                } else if let Some(folder) = path.parent().map(Path::to_path_buf) {
                    self.set_sidebar_folder(folder.parent().map(Path::to_path_buf));
                    self.set_selected_sidebar(Some(folder.clone()));
                    self.request_sidebar_list();
                    self.open_folder_async(folder, Some(path), false, true, false);
                    return;
                }
            }
        }

        self.set_sidebar_folder(None);
        self.request_sidebar_list();
    }

    fn request_redraw(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    fn push_deferred(&mut self, act: DeferredAction) {
        self.deferred_actions.push_back(act);
    }

    /// 是否需要进入硬件 VSync 连续帧循环（被遮挡时自动退出，防止 100% CPU 空转）。
    pub fn needs_vsync_loop(&self) -> bool {
        if self.is_occluded {
            return false;
        }
        (self.config.mode == ViewMode::Comic && (self.scroll_animating || self.auto_scrolling))
            || !self.pending_gpu_uploads.is_empty()
    }

    fn enqueue_gpu_upload(&mut self, key: TextureKey, img: Arc<DecodedImage>, front: bool) {
        if self.renderer.has_gpu_texture(&key) || !self.pending_gpu_keys.insert(key.clone()) {
            return;
        }
        if front {
            self.pending_gpu_uploads.push_front((key, img));
        } else {
            self.pending_gpu_uploads.push_back((key, img));
        }
    }

    /// 每 VSync 帧：跳过无效/重复项直到真正完成 1 次 GPU 纹理上传 -> 步进滚动物理 -> 直接 Present(1, 0)。
    pub fn step_vsync_frame(&mut self) {
        let now = Instant::now();
        let dt = (now - self.last_anim_tick).as_secs_f64().clamp(0.0005, 0.05);
        self.last_anim_tick = now;

        // 1. 每帧真正上传至多 1 张有效纹理，重复项或已离屏过期宽度项同帧直接跳过不浪费 VSync
        while let Some((key, img)) = self.pending_gpu_uploads.pop_front() {
            self.pending_gpu_keys.remove(&key);
            if self.config.mode == ViewMode::Comic
                && self.comic_decode_width > 0
                && key.max_width != self.comic_decode_width
            {
                continue;
            }
            if !self.renderer.has_gpu_texture(&key) {
                self.renderer.upload_texture(key, &img);
                break;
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

        // 4. 直接渲染并立刻 ValidateRect 防止冗余 WM_PAINT 双次 Present(1)
        self.paint();
        unsafe {
            let _ = ValidateRect(self.hwnd, None);
        }
        self.update_tick_timer();
    }

    fn update_tick_timer(&mut self) {
        let need_tick = !self.is_occluded
            && !self.needs_vsync_loop()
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

    fn update_sidebar_hide_timer(&mut self) {
        let need = self.is_fullscreen && (self.sidebar_visible_fs || self.topbar_visible_fs);
        if need && !self.sidebar_hide_timer_active {
            unsafe {
                SetTimer(self.hwnd, TIMER_SIDEBAR_HIDE, 300, None);
            }
            self.sidebar_hide_timer_active = true;
        } else if !need && self.sidebar_hide_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_SIDEBAR_HIDE);
            }
            self.sidebar_hide_timer_active = false;
        }
    }

    fn set_occluded(&mut self, occluded: bool) {
        if self.is_occluded == occluded {
            return;
        }
        self.is_occluded = occluded;
        if occluded && !self.occlusion_timer_active {
            unsafe {
                SetTimer(self.hwnd, TIMER_OCCLUSION_CHECK, 250, None);
            }
            self.occlusion_timer_active = true;
        } else if !occluded && self.occlusion_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_OCCLUSION_CHECK);
            }
            self.occlusion_timer_active = false;
        }
        self.update_tick_timer();
    }

    fn next_load_epoch(&mut self) -> u64 {
        self.load_epoch = self.load_epoch.wrapping_add(1).max(1);
        self.worker.set_load_epoch(self.load_epoch);
        self.cancel_sidebar_probes();
        self.inflight_decodes.clear();
        self.inflight_gifs.clear();
        self.pending_gpu_uploads.clear();
        self.pending_gpu_keys.clear();
        self.active_primary_ready = None;
        self.active_secondary_ready = None;
        self.scroll_animating = false;
        self.auto_scrolling = false;
        self.last_sync_scroll_y = f64::NAN;
        self.last_comic_displayed_idx = None;
        self.update_tick_timer();
        self.load_epoch
    }

    fn cancel_sidebar_probes(&mut self) -> u64 {
        self.probe_epoch = self.probe_epoch.wrapping_add(1).max(1);
        self.worker.set_probe_epoch(self.probe_epoch);
        self.probe_epoch
    }

    fn recompute_layout(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let scale = self.renderer.dpi_scale();
        let dip_w = (rc.right - rc.left).max(1) as f32 / scale;
        let dip_h = (rc.bottom - rc.top).max(1) as f32 / scale;
        let top_vis = !self.is_fullscreen || self.topbar_visible_fs;
        self.layout = UiLayout::compute(dip_w, dip_h, self.is_fullscreen, self.config.mode, top_vis);
    }

    fn on_viewport_changed(&mut self, redecode_now: bool) {
        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            self.resize_comic_display(redecode_now);
            if !redecode_now {
                unsafe {
                    SetTimer(self.hwnd, TIMER_WIDTH_DEBOUNCE, 180, None);
                }
            }
        } else if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            // 修复图片模式改窗口/F11/换 DPI 变空白：触发新分辨率分桶加载，同时保留旧纹理显示不闪烁
            let decode_w = self.get_image_decode_width();
            let (p1, p2) = self.active_image_paths();
            if let Some(p) = p1 {
                self.ensure_image_loaded(self.current_image_index, p, decode_w, Priority::High);
            }
            if let Some(p) = p2 {
                self.ensure_image_loaded(self.current_image_index + 1, p, decode_w, Priority::High);
            }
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
        let (epoch, probe_epoch) = if ignore_if_empty {
            // 侧栏单击使用独立 probe_epoch，连续点击 A->B 或双击进目录时互不竞态且不打断当前阅读
            let pe = self.cancel_sidebar_probes();
            (self.load_epoch, Some(pe))
        } else {
            let e = self.next_load_epoch();
            self.current_folder = Some(folder.clone());
            self.update_sidebar_current_highlight();
            (e, None)
        };
        self.worker.submit(
            Priority::High,
            WorkerJob::ListFolderImages {
                epoch,
                probe_epoch,
                folder,
                start_file,
                update_sidebar,
                select_in_sidebar,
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
        is_sidebar_probe: bool,
    ) {
        if images.is_empty() && is_sidebar_probe {
            return;
        }
        if is_sidebar_probe {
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
        self.inflight_gifs.clear();
        self.renderer.prune_gif_textures(&HashSet::new());
        self.comic_pages.clear();
        self.comic_page_tops.clear();
        self.comic_scroll_y = 0.0;
        self.comic_target_scroll_y = 0.0;
        self.last_sync_scroll_y = f64::NAN;
        self.last_comic_displayed_idx = None;
        self.title_text.clear();
        self.top_page_text.clear();

        if update_sidebar {
            self.set_sidebar_folder(Some(folder.clone()));
            self.request_sidebar_list();
        } else if select_in_sidebar {
            self.set_selected_sidebar(Some(folder));
            self.scroll_sidebar_to_selected();
        }

        if self.image_files.is_empty() {
            self.show_jump_overlay = false;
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

    fn compute_comic_decode_width(&self, display_width: f64) -> u32 {
        let px = (display_width * self.renderer.dpi_scale().max(1.0) as f64).round() as u32;
        px.clamp(64, 2880)
    }

    fn init_comic_mode(&mut self, start_index: usize) {
        let display_w = self.get_comic_display_width();
        self.comic_display_width = display_w;
        self.comic_decode_width = self.compute_comic_decode_width(display_w);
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
        self.comic_scroll_y = self
            .comic_page_tops
            .get(idx)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, self.comic_max_scroll());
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
            self.comic_page_tops[i + 1] =
                self.comic_page_tops[i] + self.comic_pages[i].height + gap;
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
        let probe =
            self.comic_scroll_y + (self.layout.content_rect.height() as f64 * 0.35).min(220.0);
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
        if self.last_comic_displayed_idx != Some(center) {
            self.update_comic_indicators(center);
        }

        let up = self.config.preload_up_count.clamp(0, 50) as usize;
        let down = self.config.preload_down_count.clamp(0, 50) as usize;
        let load_first = vis_first.saturating_sub(up);
        let load_last = (vis_last + down).min(self.comic_pages.len() - 1);

        let decode_w = if self.comic_decode_width > 0 {
            self.comic_decode_width
        } else {
            let w = self.compute_comic_decode_width(self.comic_display_width.max(100.0));
            self.comic_decode_width = w;
            w
        };

        // 仅在存在 GIF 时才构建活跃集合并释放离屏 GIF（避免常规纯静态漫画每 48px 分配 HashSet）
        if !self.gif_players.is_empty() {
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
            self.renderer.prune_gif_textures(&active_gif_paths);
        }

        let mut uploaded_idle = false;
        let mut min_dirty_top: Option<usize> = None;

        for i in load_first..=load_last {
            let is_visible = i >= vis_first && i <= vis_last;
            let page = &self.comic_pages[i];
            if page.failed {
                continue;
            }
            if page.is_gif {
                let path = page.path.clone();
                if !self.gif_players.contains_key(&path) && self.inflight_gifs.insert(path.clone())
                {
                    let prio = if is_visible {
                        Priority::High
                    } else {
                        Priority::Normal
                    };
                    self.worker.submit(
                        prio,
                        WorkerJob::OpenGif {
                            epoch: self.load_epoch,
                            page_index: i,
                            path,
                            for_image_mode: false,
                        },
                    );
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
                if let Some(dirty) =
                    self.record_measured_page_height(i, cpu_img.orig_width, cpu_img.orig_height)
                {
                    min_dirty_top = Some(min_dirty_top.map_or(dirty, |m| m.min(dirty)));
                }
                if self.scroll_animating || self.auto_scrolling {
                    self.enqueue_gpu_upload(key, cpu_img, is_visible);
                } else {
                    self.renderer.upload_texture(key, &cpu_img);
                    uploaded_idle = true;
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

        if let Some(dirty_from) = min_dirty_top {
            self.rebuild_comic_tops(dirty_from);
            self.clamp_comic_scroll();
        }
        if uploaded_idle {
            self.renderer.flush_uploads();
        }

        // 安排附近未测量页的头尺寸探测（220ms 防抖）
        let m_first = vis_first.saturating_sub(8);
        let m_last = (vis_last + 16).min(self.comic_pages.len() - 1);
        self.premeasure_range = Some((m_first, m_last));
        unsafe {
            SetTimer(self.hwnd, TIMER_PREMEASURE, 220, None);
        }
        self.update_tick_timer();
    }

    /// 记录单页测量尺寸（仅更新 `height` 与视口上方滚动补偿，延迟统一 `rebuild_comic_tops` 避免 O(B·N)）。
    fn record_measured_page_height(
        &mut self,
        page_index: usize,
        w: u32,
        h: u32,
    ) -> Option<usize> {
        if page_index >= self.comic_pages.len() || w == 0 || h == 0 {
            return None;
        }
        let aspect = h as f64 / w as f64;
        let display_w = self.comic_display_width.max(100.0);
        let new_h = display_w * aspect;
        let old_h = self.comic_pages[page_index].height;

        let page = &mut self.comic_pages[page_index];
        page.aspect_ratio = aspect;
        page.measured = true;
        page.measuring = false;

        let delta = new_h - old_h;
        if delta.abs() < 1e-4 {
            return None;
        }
        page.height = new_h;

        let page_bottom_before = self.comic_page_tops[page_index] + old_h;
        let is_above_viewport =
            self.comic_scroll_y > 0.0 && page_bottom_before <= self.comic_scroll_y + 1.0;
        if is_above_viewport {
            self.comic_scroll_y = (self.comic_scroll_y + delta).max(0.0);
            self.comic_target_scroll_y = (self.comic_target_scroll_y + delta).max(0.0);
        }
        Some(page_index)
    }

    fn clamp_comic_scroll(&mut self) {
        let max_s = self.comic_max_scroll();
        self.comic_scroll_y = self.comic_scroll_y.clamp(0.0, max_s);
        self.comic_target_scroll_y = self.comic_target_scroll_y.clamp(0.0, max_s);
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

    /// 调整漫画显示宽度：保留当前页内阅读比例不跳回页顶；`redecode = false` 时沿用旧纹理防闪烁。
    fn resize_comic_display(&mut self, redecode: bool) {
        if self.comic_pages.is_empty() {
            return;
        }
        let anchor_idx = self.comic_page_at_offset(self.comic_scroll_y);
        let old_top = self.comic_page_tops.get(anchor_idx).copied().unwrap_or(0.0);
        let old_page_h = self.comic_pages[anchor_idx].height.max(1.0);
        let frac_in_page = ((self.comic_scroll_y - old_top) / old_page_h).clamp(0.0, 1.0);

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

        let new_top = self.comic_page_tops.get(anchor_idx).copied().unwrap_or(0.0);
        let new_page_h = self.comic_pages[anchor_idx].height;
        self.comic_scroll_y = (new_top + frac_in_page * new_page_h).clamp(0.0, self.comic_max_scroll());
        self.comic_target_scroll_y = self.comic_scroll_y;
        self.last_sync_scroll_y = self.comic_scroll_y;

        if redecode {
            let new_dec_w = self.compute_comic_decode_width(new_w);
            if new_dec_w != self.comic_decode_width {
                self.comic_decode_width = new_dec_w;
                self.pending_gpu_uploads.clear();
                self.pending_gpu_keys.clear();
            }
            self.sync_comic_window();
        }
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

    // --- 图片模式核心逻辑（粗粒度分辨率分桶 + 完整双页邻页预加载） ---

    /// 粗粒度解码宽度分桶，避免窗口微调 1px 就全量失效重解码。
    fn get_image_decode_width(&self) -> u32 {
        let w = (self.layout.content_rect.width() as f64).max(400.0);
        let px = (w * self.renderer.dpi_scale().max(1.0) as f64 * 1.5).round() as u32;
        if px <= 1280 {
            1280
        } else if px <= 1920 {
            1920
        } else if px <= 2560 {
            2560
        } else {
            3840
        }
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
        self.active_primary_ready = None;
        self.active_secondary_ready = None;

        self.update_image_indicators();

        let decode_w = self.get_image_decode_width();
        let (p1, p2) = self.active_image_paths();

        // 仅保留当前显示的 GIF 播放器与显存纹理
        let mut active_gifs = HashSet::new();
        if let Some(ref p) = p1 {
            if navigation::is_gif_path(p) {
                active_gifs.insert(p.clone());
            }
        }
        if let Some(ref p) = p2 {
            if navigation::is_gif_path(p) {
                active_gifs.insert(p.clone());
            }
        }
        self.gif_players.retain(|k, _| active_gifs.contains(k));
        self.renderer.prune_gif_textures(&active_gifs);

        if let Some(path) = p1 {
            self.ensure_image_loaded(idx, path, decode_w, Priority::High);
        }
        if let Some(path) = p2 {
            self.ensure_image_loaded(idx + 1, path, decode_w, Priority::High);
        }

        // 双页模式预加载完整相邻跨页 [+2, +3, +4, +5, -2, -1]，单页模式预加载 [+1, +2, -1]
        let offsets: &[isize] = if self.config.dual_page_mode {
            &[2, 3, 4, 5, -2, -1]
        } else {
            &[1, 2, -1]
        };
        for &offset in offsets {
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

    fn mark_active_image_ready(&mut self, key: &TextureKey) {
        let (p1, p2) = self.active_image_paths();
        if p1.as_deref().map(|p| navigation::paths_equal_ci(p, &key.path)).unwrap_or(false) {
            self.active_primary_ready = Some(key.clone());
        }
        if p2.as_deref().map(|p| navigation::paths_equal_ci(p, &key.path)).unwrap_or(false) {
            self.active_secondary_ready = Some(key.clone());
        }
    }

    fn ensure_image_loaded(
        &mut self,
        page_index: usize,
        path: PathBuf,
        decode_w: u32,
        prio: Priority,
    ) {
        if navigation::is_gif_path(&path) {
            if !self.gif_players.contains_key(&path) && self.inflight_gifs.insert(path.clone()) {
                self.worker.submit(
                    prio,
                    WorkerJob::OpenGif {
                        epoch: self.load_epoch,
                        page_index,
                        path,
                        for_image_mode: true,
                    },
                );
            }
            return;
        }
        let key = TextureKey {
            path: path.clone(),
            max_width: decode_w,
        };
        if self.renderer.has_gpu_texture(&key) {
            if prio == Priority::High {
                self.mark_active_image_ready(&key);
            }
            return;
        }
        if let Some(img) = self.cpu_cache.get(&key).cloned() {
            if prio == Priority::High {
                self.renderer.upload_texture(key.clone(), &img);
                self.renderer.flush_uploads();
                self.mark_active_image_ready(&key);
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

    fn lookup_orig_size_for_key(&self, path: &Path, key_opt: Option<&TextureKey>) -> Option<(u32, u32)> {
        if let Some(gif) = self.gif_players.get(path) {
            return Some((gif.canvas_w, gif.canvas_h));
        }
        if let Some(k) = key_opt {
            if let Some(img) = self.cpu_cache.peek(k) {
                return Some((img.orig_width, img.orig_height));
            }
        }
        let fallback_key = TextureKey {
            path: path.to_path_buf(),
            max_width: self.get_image_decode_width(),
        };
        self.cpu_cache
            .peek(&fallback_key)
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
        let (p1, p2) = self.active_image_paths();
        let Some(p1) = p1 else { return };
        let Some((w1, h1)) = self.lookup_orig_size_for_key(&p1, self.active_primary_ready.as_ref())
        else {
            return;
        };

        let dpi_scale = self.renderer.dpi_scale().max(0.5) as f64;
        let mut nat_w = w1 as f64 / dpi_scale;
        let mut nat_h = h1 as f64 / dpi_scale;
        if let Some(p2) = p2 {
            if let Some((w2, h2)) =
                self.lookup_orig_size_for_key(&p2, self.active_secondary_ready.as_ref())
            {
                nat_w += w2 as f64 / dpi_scale + 4.0;
                nat_h = nat_h.max(h2 as f64 / dpi_scale);
            }
        }

        // 旋转 90°/270° 时对调外接宽高，与 renderer.rs 的 FitWindow 基准保持完全一致
        let rot_quad = ((self.image_rotation.round() as i32).rem_euclid(360)) / 90;
        if rot_quad == 1 || rot_quad == 3 {
            std::mem::swap(&mut nat_w, &mut nat_h);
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
            if self.current_folder.is_some() {
                self.request_sibling_folder(true);
            }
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
            if self.current_folder.is_some() {
                self.request_sibling_folder(false);
            }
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

    /// 文件删除完成后清理缓存、更新侧栏计数并切到下一张；
    /// 若删掉的是当前目录最后一张图（含目录变空），则尝试切到下一个同级目录，无下一目录时再回退到上一张。
    fn finalize_image_deleted(&mut self, deleted_path: &Path) {
        self.gif_players.remove(deleted_path);
        self.cpu_cache
            .remove_matching(|k| navigation::paths_equal_ci(&k.path, deleted_path));
        self.renderer.remove_textures_for_path(deleted_path);

        let deleted_from_current = if let Some(pos) = self
            .image_files
            .iter()
            .position(|p| navigation::paths_equal_ci(p, deleted_path))
        {
            self.image_files.remove(pos);
            if self.current_image_index > pos {
                self.current_image_index = self.current_image_index.saturating_sub(1);
            }
            true
        } else {
            false
        };

        // 同步更新左侧目录列表中当前目录的张数显示
        if let Some(ref cur_folder) = self.current_folder {
            let new_count = self.image_files.len();
            for entry in &mut self.sidebar_entries {
                if navigation::paths_equal_ci(&entry.path, cur_folder) {
                    entry.count_text = if new_count > 0 {
                        new_count.to_string()
                    } else {
                        String::new()
                    };
                }
            }
        }

        self.comic_pages.clear();
        self.comic_page_tops.clear();

        if self.image_files.is_empty() {
            self.show_jump_overlay = false;
            self.title_text.clear();
            self.top_page_text.clear();
            self.status_text.clear();
            self.toast_expire = None;
            self.toast_text.clear();
            self.active_primary_ready = None;
            self.active_secondary_ready = None;
            if deleted_from_current && self.current_folder.is_some() {
                self.request_sibling_folder(true);
            }
            self.request_redraw();
            return;
        }
        if self.current_image_index >= self.image_files.len() {
            if deleted_from_current && self.current_folder.is_some() {
                self.active_primary_ready = None;
                self.active_secondary_ready = None;
                self.request_sibling_folder(true);
                self.request_redraw();
                return;
            }
            self.current_image_index = self.image_files.len() - 1;
        }
        self.show_image(self.current_image_index);
    }

    // --- 侧栏异步导航 ---

    fn set_sidebar_folder(&mut self, folder: Option<PathBuf>) {
        self.sidebar_title_cached = folder
            .as_deref()
            .map(navigation::display_name)
            .unwrap_or_else(|| "计算机".to_string());
        self.sidebar_folder = folder;
    }

    fn set_selected_sidebar(&mut self, path: Option<PathBuf>) {
        self.selected_sidebar_path = path;
        for e in &mut self.sidebar_entries {
            e.is_selected = self
                .selected_sidebar_path
                .as_deref()
                .map(|s| navigation::paths_equal_ci(&e.path, s))
                .unwrap_or(false);
        }
    }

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
            if target_y < self.sidebar_scroll_y
                || target_y + SIDEBAR_ITEM_HEIGHT > self.sidebar_scroll_y + list_h
            {
                self.sidebar_scroll_y = (target_y - list_h * 0.35).clamp(0.0, max_s);
            }
        }
    }

    fn sidebar_go_up(&mut self) {
        let Some(child) = self.sidebar_folder.clone() else {
            return;
        };
        let parent = child.parent().map(Path::to_path_buf);
        self.set_sidebar_folder(parent);
        self.set_selected_sidebar(Some(child));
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

    fn apply_saved_settings(&mut self, new_cfg: AppConfig) {
        let old_bg = self.config.background_color.clone();
        let old_dual = self.config.dual_page_mode;
        let old_rtl = self.config.right_to_left;
        let old_fit = self.config.fit_mode;
        let old_width = self.config.comic_width_ratio;
        let old_gap = self.config.comic_page_gap;

        self.config = new_cfg;
        save_config(&mut self.config);

        if !old_bg.eq_ignore_ascii_case(&self.config.background_color) {
            self.bg_color =
                d2d_color_from_hex(&self.config.background_color, d2d_rgba(26, 26, 26, 255));
        }

        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            let width_changed = (old_width - self.config.comic_width_ratio).abs() > 1e-4;
            if width_changed || (old_gap - self.config.comic_page_gap).abs() > 1e-4 {
                self.rebuild_comic_tops(0);
                self.resize_comic_display(width_changed);
            } else {
                self.sync_comic_window();
            }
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
                    self.copy_image_seq = self.copy_image_seq.wrapping_add(1);
                    self.worker.submit(
                        Priority::High,
                        WorkerJob::CopyFullImage {
                            copy_seq: self.copy_image_seq,
                            path: p,
                        },
                    );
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
        let mut uploaded_idle = false;
        let mut min_dirty_top: Option<usize> = None;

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
                        if let Some(dirty) =
                            self.record_measured_page_height(page_index, orig_w, orig_h)
                        {
                            min_dirty_top = Some(min_dirty_top.map_or(dirty, |m| m.min(dirty)));
                        }
                        // 忽略过期宽度任务的显存上传（已安全存入 CPU LRU）
                        if self.comic_decode_width > 0 && max_width != self.comic_decode_width {
                            continue;
                        }
                        if self.scroll_animating || self.auto_scrolling {
                            let vh = self.layout.content_rect.height() as f64;
                            let vf = self.comic_page_at_offset(self.comic_scroll_y);
                            let vl = self.comic_page_at_offset(self.comic_scroll_y + vh);
                            let is_vis = page_index >= vf && page_index <= vl;
                            self.enqueue_gpu_upload(key, img, is_vis);
                        } else {
                            self.renderer.upload_texture(key, &img);
                            uploaded_idle = true;
                            need_redraw = true;
                        }
                    } else {
                        let (p1, p2) = self.active_image_paths();
                        let is_active = p1
                            .as_deref()
                            .map(|p| navigation::paths_equal_ci(p, &path))
                            .unwrap_or(false)
                            || p2
                                .as_deref()
                                .map(|p| navigation::paths_equal_ci(p, &path))
                                .unwrap_or(false);
                        if is_active {
                            self.renderer.upload_texture(key.clone(), &img);
                            self.mark_active_image_ready(&key);
                            self.recompute_image_base_fit();
                            uploaded_idle = true;
                            need_redraw = true;
                        }
                    }
                }
                WorkerResult::GifOpened {
                    epoch,
                    page_index,
                    path,
                    for_image_mode,
                    gif,
                } => {
                    self.inflight_gifs.remove(&path);
                    if epoch != self.load_epoch {
                        continue;
                    }
                    let Some(player) = gif else {
                        if !for_image_mode && page_index < self.comic_pages.len() {
                            self.comic_pages[page_index].failed = true;
                        }
                        continue;
                    };
                    let cw = player.canvas_w;
                    let ch = player.canvas_h;
                    self.gif_players.insert(path, player);
                    if !for_image_mode {
                        if let Some(dirty) = self.record_measured_page_height(page_index, cw, ch) {
                            min_dirty_top = Some(min_dirty_top.map_or(dirty, |m| m.min(dirty)));
                        }
                    } else {
                        self.recompute_image_base_fit();
                    }
                    self.update_tick_timer();
                    need_redraw = true;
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
                        if let Some(dirty) = self.record_measured_page_height(page_index, w, h) {
                            min_dirty_top = Some(min_dirty_top.map_or(dirty, |m| m.min(dirty)));
                            need_redraw = true;
                        }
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
                            is_selected: self
                                .selected_sidebar_path
                                .as_deref()
                                .map(|s| navigation::paths_equal_ci(d, s))
                                .unwrap_or(false),
                        })
                        .collect();
                    self.scroll_sidebar_to_selected();
                    need_redraw = true;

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
                    probe_epoch,
                    folder,
                    images,
                    start_file,
                    update_sidebar,
                    select_in_sidebar,
                } => {
                    let is_probe = probe_epoch.is_some();
                    if let Some(pe) = probe_epoch {
                        if pe != self.probe_epoch {
                            continue;
                        }
                    } else if epoch != self.load_epoch {
                        continue;
                    }
                    self.on_folder_images_loaded(
                        folder,
                        images,
                        start_file,
                        update_sidebar,
                        select_in_sidebar,
                        is_probe,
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
                        if self.config.mode == ViewMode::Image
                            && !self.image_files.is_empty()
                            && self.current_image_index >= self.image_files.len()
                        {
                            self.show_image(self.image_files.len() - 1);
                        }
                        self.show_status(if next {
                            "已是最后一个文件夹"
                        } else {
                            "已是第一个文件夹"
                        });
                        need_redraw = true;
                    }
                }
                WorkerResult::FullImageForClipboard { copy_seq, image } => {
                    if copy_seq != self.copy_image_seq {
                        continue;
                    }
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

        // 本批次统一重建一次前缀和（O(N) 替代 O(B·N)），若页面变矮导致新页进入视口则补同步窗口
        if let Some(dirty_from) = min_dirty_top {
            let vh = self.layout.content_rect.height() as f64;
            let old_vis_last = self.comic_page_at_offset(self.comic_scroll_y + vh);
            self.rebuild_comic_tops(dirty_from);
            self.clamp_comic_scroll();
            let new_vis_last = self.comic_page_at_offset(self.comic_scroll_y + vh);
            if new_vis_last > old_vis_last {
                self.sync_comic_window();
            }
        }
        if uploaded_idle {
            self.renderer.flush_uploads();
        }
        if need_redraw {
            self.request_redraw();
        }
    }

    // --- 静止状态辅助定时器（流式 GIF / Toast / 遮挡恢复） ---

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

    /// 设备丢失重建后立即从 CPU LRU 补传当前可见页，避免闪灰块。
    fn reupload_visible_textures_after_recovery(&mut self) {
        match self.config.mode {
            ViewMode::Comic if !self.comic_pages.is_empty() => {
                let vh = self.layout.content_rect.height() as f64;
                let first = self.comic_page_at_offset(self.comic_scroll_y);
                let last = self.comic_page_at_offset(self.comic_scroll_y + vh);
                let dw = self.comic_decode_width.max(64);
                for i in first..=last {
                    let key = TextureKey {
                        path: self.comic_pages[i].path.clone(),
                        max_width: dw,
                    };
                    if let Some(img) = self.cpu_cache.peek(&key).cloned() {
                        self.renderer.upload_texture(key, &img);
                    }
                }
            }
            ViewMode::Image => {
                for key_opt in [
                    self.active_primary_ready.clone(),
                    self.active_secondary_ready.clone(),
                ] {
                    if let Some(k) = key_opt {
                        if let Some(img) = self.cpu_cache.peek(&k).cloned() {
                            self.renderer.upload_texture(k, &img);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // --- 渲染入口 ---

    fn paint(&mut self) {
        // 防御性同步交换链尺寸与当前客户区物理像素尺寸，杜绝全屏/DPI/窗口切换出现黑边
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let cw = (rc.right - rc.left).max(0) as u32;
        let ch = (rc.bottom - rc.top).max(0) as u32;
        if cw > 0 && ch > 0 && self.renderer.phys_size() != (cw, ch) {
            let _ = self.renderer.resize(cw, ch);
            self.recompute_layout();
        }

        let show_top = !self.is_fullscreen || self.topbar_visible_fs;
        let show_side = !self.is_fullscreen || self.sidebar_visible_fs;
        let show_status = !self.is_fullscreen && !self.status_text.is_empty();
        let show_toast = self.is_fullscreen && self.toast_expire.is_some();

        // 侧栏隐藏时（如全屏漫画滚动）零分配跳过侧栏列表构建
        let sidebar_items: Vec<SidebarRenderItem<'_>> = if show_side {
            self.sidebar_entries
                .iter()
                .enumerate()
                .map(|(idx, e)| SidebarRenderItem {
                    name: &e.name,
                    count_text: &e.count_text,
                    is_current: e.is_current,
                    is_selected: e.is_selected,
                    is_hovered: self.sidebar_hovered_idx == Some(idx),
                })
                .collect()
        } else {
            Vec::new()
        };

        // 构建漫画模式当前可见切片
        let mut comic_slices: Vec<ComicDrawSlice<'_>> = Vec::new();
        if self.config.mode == ViewMode::Comic && !self.comic_pages.is_empty() {
            let vh = self.layout.content_rect.height() as f64;
            let first = self.comic_page_at_offset(self.comic_scroll_y);
            let last = self.comic_page_at_offset(self.comic_scroll_y + vh);
            let decode_w = self.comic_decode_width.max(64);
            let gap = self.config.comic_page_gap.clamp(0.0, 40.0);

            for i in first..=last {
                let page = &self.comic_pages[i];
                let y = (self.comic_page_tops[i] - self.comic_scroll_y + gap * 0.5) as f32;
                let gif = if page.is_gif {
                    self.gif_players.get(&page.path).map(|g| GifFrameRef {
                        path: &page.path,
                        frame_gen: g.frame_gen,
                        image: &g.current_frame,
                    })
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
                    gif,
                });
            }
        }

        // 构建图片模式快照（优先使用已就绪纹理键，防止改窗/DPI 切换瞬间空白）
        let image_state = if self.config.mode == ViewMode::Image && !self.image_files.is_empty() {
            let decode_w = self.get_image_decode_width();
            let (p1, p2) = self.active_image_paths();

            let key1 = p1.as_ref().map(|path| {
                let target = TextureKey {
                    path: path.clone(),
                    max_width: decode_w,
                };
                if self.renderer.has_gpu_texture(&target) {
                    target
                } else if let Some(ref ready) = self.active_primary_ready {
                    if navigation::paths_equal_ci(&ready.path, path) {
                        ready.clone()
                    } else {
                        target
                    }
                } else {
                    target
                }
            });
            let key2 = p2.as_ref().map(|path| {
                let target = TextureKey {
                    path: path.clone(),
                    max_width: decode_w,
                };
                if self.renderer.has_gpu_texture(&target) {
                    target
                } else if let Some(ref ready) = self.active_secondary_ready {
                    if navigation::paths_equal_ci(&ready.path, path) {
                        ready.clone()
                    } else {
                        target
                    }
                } else {
                    target
                }
            });

            let primary_orig = p1
                .as_deref()
                .and_then(|p| self.lookup_orig_size_for_key(p, key1.as_ref()));
            let secondary_orig = p2
                .as_deref()
                .and_then(|p| self.lookup_orig_size_for_key(p, key2.as_ref()));

            let primary_gif = p1.as_deref().and_then(|p| {
                self.gif_players.get(p).map(|g| GifFrameRef {
                    path: &g.path,
                    frame_gen: g.frame_gen,
                    image: &g.current_frame,
                })
            });
            let secondary_gif = p2.as_deref().and_then(|p| {
                self.gif_players.get(p).map(|g| GifFrameRef {
                    path: &g.path,
                    frame_gen: g.frame_gen,
                    image: &g.current_frame,
                })
            });

            Some(ImageModeDrawState {
                primary_key: key1,
                primary_gif,
                primary_orig_size: primary_orig,
                secondary_key: key2,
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

        let outcome = {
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
                sidebar_title: &self.sidebar_title_cached,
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
            self.renderer.render(&frame)
        };

        match outcome {
            PresentOutcome::Presented => {
                if self.is_occluded {
                    self.set_occluded(false);
                }
            }
            PresentOutcome::Occluded => {
                self.set_occluded(true);
            }
            PresentOutcome::DeviceLost => {
                if self.renderer.recreate_if_lost().is_ok() {
                    self.reupload_visible_textures_after_recovery();
                    self.request_redraw();
                }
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

    fn is_alt_down() -> bool {
        unsafe { (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 }
    }

    fn on_mouse_move(&mut self, lparam: LPARAM) {
        if !self.mouse_tracked {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.mouse_tracked = true;
        }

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

        // 全屏自动显示与保持顶栏/侧栏（侧栏显示期间指针在 SIDEBAR_WIDTH 内持续保持悬停）
        if self.is_fullscreen {
            let mut fs_bar_changed = false;
            if x <= 40.0 {
                if !self.sidebar_visible_fs {
                    self.sidebar_visible_fs = true;
                    fs_bar_changed = true;
                }
                self.sidebar_hovering = true;
            } else if self.sidebar_visible_fs && x <= SIDEBAR_WIDTH {
                self.sidebar_hovering = true;
            } else if x > 280.0 {
                self.sidebar_hovering = false;
            }

            if y <= 40.0 {
                if !self.topbar_visible_fs {
                    self.topbar_visible_fs = true;
                    fs_bar_changed = true;
                }
                self.topbar_hovering = true;
            } else if y > 80.0 {
                self.topbar_hovering = false;
            }

            if fs_bar_changed {
                self.recompute_layout();
                self.update_sidebar_hide_timer();
                self.request_redraw();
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

    fn on_mouse_leave(&mut self) {
        self.mouse_tracked = false;
        self.sidebar_hovering = false;
        self.topbar_hovering = false;
        if self.hovered_btn != HoveredButton::None || self.sidebar_hovered_idx.is_some() {
            self.hovered_btn = HoveredButton::None;
            self.sidebar_hovered_idx = None;
            self.request_redraw();
        }
    }

    fn on_capture_changed(&mut self) {
        let mut changed = false;
        if self.jump_dragging_slider {
            self.jump_dragging_slider = false;
            changed = true;
        }
        if self.image_panning {
            self.image_panning = false;
            self.image_drag_moved = false;
            changed = true;
        }
        if changed {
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

        // 2. 快速跳转浮层（点外部直接关闭而不穿透翻页）
        if self.show_jump_overlay {
            if l.jump_overlay_rect.contains(x, y) {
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
            } else {
                self.show_jump_overlay = false;
                self.request_redraw();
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
                self.push_deferred(DeferredAction::DeleteCurrentImage);
                return;
            }
            if l.btn_mode_rect.contains(x, y) {
                self.toggle_mode();
                return;
            }
            if l.btn_settings_rect.contains(x, y) {
                self.push_deferred(DeferredAction::OpenSettings);
                return;
            }
            if l.btn_help_rect.contains(x, y) {
                self.show_help_overlay = !self.show_help_overlay;
                self.request_redraw();
                return;
            }
            if !self.is_fullscreen {
                if is_double_click {
                    self.push_deferred(DeferredAction::ToggleMaximize);
                } else {
                    self.push_deferred(DeferredAction::StartTitlebarDrag);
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
                    // 双击进下级目录时立即作废第一次单击发出的 probe，防止封面图劫持视图
                    self.cancel_sidebar_probes();
                    self.set_selected_sidebar(None);
                    self.set_sidebar_folder(Some(path));
                    self.request_sidebar_list();
                } else {
                    self.set_selected_sidebar(Some(path.clone()));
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
            self.push_deferred(DeferredAction::OpenContextMenu);
        } else {
            self.go_prev();
        }
    }

    fn on_mouse_wheel(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let delta = ((wparam.0 >> 16) as i16) as f64;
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
                    // 仅缩放布局由 GPU 拉伸现有纹理，180ms 防抖结束再统一按新宽度重解码（零闪烁）
                    self.resize_comic_display(false);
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
                self.push_deferred(DeferredAction::SetFullscreen(false));
            }
            self.request_redraw();
            return;
        }

        if self.show_help_overlay {
            return;
        }

        // 屏蔽 Ctrl / Alt 修饰组合键，避免 Ctrl+A/W/S/R/D 等误触阅读快捷键
        if Self::is_ctrl_down() || Self::is_alt_down() {
            return;
        }

        match vk {
            x if x == VK_F11.0 => {
                self.push_deferred(DeferredAction::SetFullscreen(!self.is_fullscreen));
            }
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
                self.push_deferred(DeferredAction::DeleteCurrentImage);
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
                let raw = OsString::from_wide(&buf[..len]);
                let path = normalize_abs_path(Path::new(&raw));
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
                    let new_dec = self.compute_comic_decode_width(self.comic_display_width.max(100.0));
                    if new_dec != self.comic_decode_width {
                        self.comic_decode_width = new_dec;
                        self.pending_gpu_uploads.clear();
                        self.pending_gpu_keys.clear();
                    }
                    self.sync_comic_window();
                    self.request_redraw();
                }
            }
            TIMER_SIDEBAR_HIDE => {
                if !self.is_fullscreen {
                    self.update_sidebar_hide_timer();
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
                    self.recompute_layout();
                    self.update_sidebar_hide_timer();
                    self.request_redraw();
                }
            }
            TIMER_OCCLUSION_CHECK => {
                if self.renderer.test_occlusion_cleared() {
                    self.set_occluded(false);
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
        self.on_viewport_changed(false);
        self.request_redraw();
    }
}

/// 在不持有 `RefCell<App>` 借用时安全执行全屏切换（先设 `is_fullscreen` 状态再 `SetWindowPos`）。
pub unsafe fn apply_fullscreen_transition(
    hwnd: HWND,
    ptr: *const RefCell<App>,
    enter: bool,
) {
    let saved_wp;
    {
        let Ok(mut app) = (*ptr).try_borrow_mut() else {
            return;
        };
        if app.is_fullscreen == enter {
            return;
        }
        if enter {
            let mut wp = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut wp).is_ok() {
                app.saved_placement = Some(wp);
            }
            app.is_fullscreen = true;
            app.sidebar_visible_fs = false;
            app.topbar_visible_fs = false;
            app.sidebar_hovering = false;
            app.topbar_hovering = false;
            app.update_sidebar_hide_timer();
            saved_wp = None;
        } else {
            app.is_fullscreen = false;
            app.update_sidebar_hide_timer();
            saved_wp = app.saved_placement;
        }
    }

    // 释放 RefCell 借用后再调用同步发送 WM_SIZE 的 SetWindowPos/SetWindowPlacement
    if enter {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let mr = mi.rcMonitor;

        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE).0 as isize,
        );
        let _ = SetWindowPos(
            hwnd,
            HWND::default(),
            mr.left,
            mr.top,
            mr.right - mr.left,
            mr.bottom - mr.top,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER,
        );
    } else {
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
        );
        if let Some(wp) = saved_wp {
            let _ = SetWindowPlacement(hwnd, &wp);
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE,
            );
        } else {
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                100,
                80,
                1280,
                820,
                SWP_NOOWNERZORDER | SWP_FRAMECHANGED | SWP_NOZORDER,
            );
        }
    }

    // 检查窗口仍在后补刷新布局与重绘
    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
        if let Ok(mut app) = (*ptr).try_borrow_mut() {
            app.recompute_layout();
            app.on_viewport_changed(true);
            app.request_redraw();
        }
    }
}

/// 在不持有 `RefCell<App>` 借用的主循环顶层消费所有延迟的模态/同步 Win32 操作。
pub unsafe fn run_pending_modal_action(hwnd: HWND, ptr: *const RefCell<App>) {
    loop {
        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
            return;
        }
        let action = match (*ptr).try_borrow_mut() {
            Ok(mut app) => app.deferred_actions.pop_front(),
            Err(_) => return,
        };
        let Some(action) = action else {
            return;
        };

        match action {
            DeferredAction::OpenSettings => {
                let (cfg_copy, shared) = match (*ptr).try_borrow() {
                    Ok(app) => (app.config.clone(), app.renderer.shared_handles()),
                    Err(_) => continue,
                };
                if let Some(new_cfg) = show_settings_dialog(hwnd, cfg_copy, shared) {
                    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                        if let Ok(mut app) = (*ptr).try_borrow_mut() {
                            app.apply_saved_settings(new_cfg);
                        }
                    }
                }
            }
            DeferredAction::OpenContextMenu => {
                let (fit_mode, dual, rtl, auto_scroll) = match (*ptr).try_borrow() {
                    Ok(app) => (
                        app.config.fit_mode,
                        app.config.dual_page_mode,
                        app.config.right_to_left,
                        app.auto_scrolling,
                    ),
                    Err(_) => continue,
                };
                let cmd = show_context_menu_modal(hwnd, fit_mode, dual, rtl, auto_scroll);
                if cmd != 0 && GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                    if let Ok(mut app) = (*ptr).try_borrow_mut() {
                        app.handle_context_menu_command(cmd);
                    }
                }
            }
            DeferredAction::DeleteCurrentImage => {
                let target_info = match (*ptr).try_borrow() {
                    Ok(app) => {
                        if app.config.mode != ViewMode::Image
                            || app.image_files.is_empty()
                            || app.current_image_index >= app.image_files.len()
                        {
                            None
                        } else {
                            Some((
                                app.image_files[app.current_image_index].clone(),
                                app.config.confirm_before_delete,
                            ))
                        }
                    }
                    Err(_) => continue,
                };
                let Some((path, confirm_before)) = target_info else {
                    continue;
                };
                if !path.exists() {
                    continue;
                }
                if confirm_before {
                    let name = navigation::display_name(&path);
                    if show_message_box(
                        hwnd,
                        "确认删除",
                        &format!("确定将「{name}」移入回收站吗？"),
                        MB_YESNO | MB_ICONQUESTION,
                    ) != IDYES
                    {
                        continue;
                    }
                }
                // 先释放可能打开该文件的 GIF 句柄
                if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                    if let Ok(mut app) = (*ptr).try_borrow_mut() {
                        app.gif_players.remove(&path);
                    }
                }
                if !recycle_file(&path) {
                    let name = navigation::display_name(&path);
                    let res = show_message_box(
                        hwnd,
                        "无法移入回收站",
                        &format!(
                            "无法将「{name}」移入回收站（可能位于无回收站的磁盘或网络路径）。\n是否永久删除该文件？（此操作不可撤销）"
                        ),
                        MB_YESNO | MB_ICONWARNING,
                    );
                    if res != IDYES {
                        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                            if let Ok(mut app) = (*ptr).try_borrow_mut() {
                                app.show_status("已取消删除");
                                app.request_redraw();
                            }
                        }
                        continue;
                    }
                    if let Err(e) = fs::remove_file(&path) {
                        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                            if let Ok(mut app) = (*ptr).try_borrow_mut() {
                                app.show_status(&format!("删除失败：{e}"));
                                app.request_redraw();
                            }
                        }
                        continue;
                    }
                }
                if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                    if let Ok(mut app) = (*ptr).try_borrow_mut() {
                        app.finalize_image_deleted(&path);
                    }
                }
            }
            DeferredAction::SetFullscreen(enter) => {
                apply_fullscreen_transition(hwnd, ptr, enter);
            }
            DeferredAction::ToggleMaximize => {
                let zoomed = IsZoomed(hwnd).as_bool();
                let _ = ShowWindow(hwnd, if zoomed { SW_RESTORE } else { SW_MAXIMIZE });
            }
            DeferredAction::StartTitlebarDrag => {
                let _ = ReleaseCapture();
                SendMessageW(
                    hwnd,
                    WM_NCLBUTTONDOWN,
                    WPARAM(HTCAPTION as usize),
                    LPARAM(0),
                );
            }
            DeferredAction::ApplyDpiRect(r) => {
                let _ = SetWindowPos(
                    hwnd,
                    HWND::default(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOOWNERZORDER,
                );
                if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                    if let Ok(mut app) = (*ptr).try_borrow_mut() {
                        app.recompute_layout();
                        app.on_viewport_changed(true);
                        app.request_redraw();
                    }
                }
            }
        }
    }
}

unsafe fn show_context_menu_modal(
    hwnd: HWND,
    fit_mode: ImageFitMode,
    dual_page: bool,
    rtl: bool,
    auto_scroll: bool,
) -> u32 {
    let Ok(menu) = CreatePopupMenu() else {
        return 0;
    };
    let Ok(fit_sub) = CreatePopupMenu() else {
        let _ = DestroyMenu(menu);
        return 0;
    };
    let Ok(rot_sub) = CreatePopupMenu() else {
        let _ = DestroyMenu(fit_sub);
        let _ = DestroyMenu(menu);
        return 0;
    };

    let append = |m, flags, id: usize, text: &str| {
        let w = to_wide(text);
        let _ = AppendMenuW(m, flags, id, PCWSTR(w.as_ptr()));
    };
    let chk = |b: bool| {
        if b {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING | MF_UNCHECKED
        }
    };

    append(menu, MF_STRING, CMD_REVEAL as usize, "在资源管理器中显示");
    append(menu, MF_STRING, CMD_COPY_IMG as usize, "复制图片到剪贴板");
    append(menu, MF_STRING, CMD_COPY_PATH as usize, "复制文件路径");
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    append(
        fit_sub,
        chk(fit_mode == ImageFitMode::FitWindow),
        CMD_FIT_WINDOW as usize,
        "适应窗口 (1)",
    );
    append(
        fit_sub,
        chk(fit_mode == ImageFitMode::FitWidth),
        CMD_FIT_WIDTH as usize,
        "适应宽度 (2)",
    );
    append(
        fit_sub,
        chk(fit_mode == ImageFitMode::ActualSize),
        CMD_ACTUAL_SIZE as usize,
        "1:1 原始大小 (3)",
    );
    append(menu, MF_POPUP, fit_sub.0 as usize, "视图适应（图片模式）");

    append(rot_sub, MF_STRING, CMD_ROTATE_LEFT as usize, "向左旋转 90° (Q)");
    append(rot_sub, MF_STRING, CMD_ROTATE_RIGHT as usize, "向右旋转 90° (R)");
    append(rot_sub, MF_STRING, CMD_ROTATE_RESET as usize, "重置旋转 (0)");
    append(menu, MF_POPUP, rot_sub.0 as usize, "旋转图片（图片模式）");

    append(menu, chk(dual_page), CMD_DUAL_PAGE as usize, "双页并排模式 (D)");
    append(menu, chk(rtl), CMD_RTL as usize, "日漫从右到左 (M)");
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    append(menu, chk(auto_scroll), CMD_AUTO_SCROLL as usize, "漫画自动滚动 (A)");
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
        hwnd,
        None,
    )
    .0 as u32;
    let _ = DestroyMenu(menu);
    cmd
}

/// 主窗口 Win32 消息分发过程（通过 `RefCell<App>` 保护，禁止任何跨重入 `&mut App` 别名）。
pub unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    if msg == WM_ERASEBKGND {
        return LRESULT(1);
    }

    if msg == WM_CLOSE {
        if let Ok(mut app) = (*ptr).try_borrow_mut() {
            save_config(&mut app.config);
        }
        // 在释放 RefCell 借用后销毁窗口
        let _ = DestroyWindow(hwnd);
        return LRESULT(0);
    }

    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(ptr as *mut RefCell<App>));
        PostQuitMessage(0);
        return LRESULT(0);
    }

    // 关键：绝不可在持有 RefMut<App> 时调用 DefWindowProcW！
    // 否则 WM_WINDOWPOSCHANGED / WM_SYSCOMMAND / WM_NCLBUTTONDOWN 经 DefWindowProcW
    // 同步重入 WM_SIZE / WM_PAINT / WM_CLOSE 时 try_borrow_mut() 会失败，导致缩放/全屏丢 WM_SIZE。
    let handled: Option<LRESULT> = {
        let Ok(mut app) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let _ = BeginPaint(hwnd, &mut ps);
                app.paint();
                let _ = EndPaint(hwnd, &ps);
                Some(LRESULT(0))
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                app.on_resize(w, h);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF) as f32;
                app.renderer.set_dpi(new_dpi);
                let suggested = lparam.0 as *const RECT;
                if !suggested.is_null() {
                    app.push_deferred(DeferredAction::ApplyDpiRect(*suggested));
                }
                Some(LRESULT(0))
            }
            WM_APP_WORKER_READY => {
                app.process_worker_results();
                Some(LRESULT(0))
            }
            WM_TIMER => {
                app.on_timer(wparam.0);
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                app.on_mouse_move(lparam);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                app.on_mouse_leave();
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                app.on_capture_changed();
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                app.on_lbutton_down(lparam, false);
                Some(LRESULT(0))
            }
            WM_LBUTTONDBLCLK => {
                app.on_lbutton_down(lparam, true);
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                app.on_lbutton_up();
                Some(LRESULT(0))
            }
            WM_RBUTTONDOWN => {
                app.on_rbutton_down(lparam);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                app.on_mouse_wheel(wparam, lparam);
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                app.on_key_down((wparam.0 & 0xFFFF) as u16);
                Some(LRESULT(0))
            }
            WM_CHAR => {
                app.on_char(wparam.0 as u32);
                Some(LRESULT(0))
            }
            WM_DROPFILES => {
                app.on_drop_files(HDROP(wparam.0 as *mut c_void));
                Some(LRESULT(0))
            }
            _ => None,
        }
    };

    match handled {
        Some(res) => res,
        None => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
