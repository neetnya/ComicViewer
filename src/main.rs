#![windows_subsystem = "windows"]

mod app;
mod cache;
mod config;
mod decoder;
mod file_assoc;
mod gif_player;
mod header_probe;
mod navigation;
mod renderer;
mod settings_dialog;
mod win32_helpers;
mod worker;

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, RECT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetClientRect, GetMessageW, GetWindowLongPtrW, IsIconic,
    LoadCursorW, PeekMessageW, RegisterClassExW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, HMENU, IDC_ARROW,
    MB_ICONERROR, MB_OK, MSG, PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WM_QUIT, WNDCLASSEXW,
    WS_OVERLAPPEDWINDOW,
};

use crate::app::{main_wnd_proc, App};
use crate::win32_helpers::{load_app_icons, show_message_box};

fn main() {
    unsafe {
        // 1. 开启 Per-Monitor V2 高 DPI 感知
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // 2. 初始化主线程 COM STA（仅当成功时才在退出时配对 CoUninitialize）
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = w!("ComicViewerRustMainWindow");

        // 按系统 DPI 加载内嵌全分辨率图标（任务栏大图标 + 标题栏小图标）
        let sys_dpi = GetDpiForSystem().max(96);
        let (icon_big, icon_sm) = load_app_icons(hinst, sys_dpi);

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(main_wnd_proc),
            hInstance: hinst,
            hIcon: icon_big,
            hIconSm: icon_sm,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        // 按系统 DPI 缩放初始窗口大小（1280×820 DIP），且隐藏创建消除白屏闪烁
        let scale = sys_dpi as f32 / 96.0;
        let mut adj = RECT {
            left: 0,
            top: 0,
            right: (1280.0 * scale).round() as i32,
            bottom: (820.0 * scale).round() as i32,
        };
        let _ = AdjustWindowRectExForDpi(
            &mut adj,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE(0),
            sys_dpi,
        );

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("ComicViewer"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            adj.right - adj.left,
            adj.bottom - adj.top,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let phys_w = (rc.right - rc.left).max(1) as u32;
        let phys_h = (rc.bottom - rc.top).max(1) as u32;
        let dpi = GetDpiForWindow(hwnd).max(96) as f32;

        match App::new(hwnd, phys_w, phys_h, dpi) {
            Ok(app) => {
                // 使用 RefCell<App> 防止同步 Win32 回调重入导致 &mut App 别名 UB
                let app_ptr = Box::into_raw(Box::new(RefCell::new(app)));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);

                // 先切换全屏（若配置开启）并启动命令行目录加载，再显示窗口
                let start_fs = (*app_ptr).borrow().wants_start_fullscreen();
                if start_fs {
                    app::apply_fullscreen_transition(hwnd, app_ptr, true);
                }
                if let Ok(mut a) = (*app_ptr).try_borrow_mut() {
                    a.on_attached();
                }
                let _ = ShowWindow(hwnd, SW_SHOW);

                let mut msg = MSG::default();
                'main_loop: loop {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
                    if ptr.is_null() {
                        break 'main_loop;
                    }

                    // 在不持有 RefCell 借用时执行挂起的模态操作（设置窗 / 右键菜单 / 删除确认）
                    app::run_pending_modal_action(hwnd, ptr);

                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
                    if ptr.is_null() {
                        break 'main_loop;
                    }

                    // 最小化或被遮挡时绝不进入 PeekMessage 紧循环，防止 100% CPU 空转
                    let minimized = IsIconic(hwnd).as_bool();
                    let animating = !minimized
                        && (*ptr)
                            .try_borrow()
                            .map(|a| a.needs_vsync_loop())
                            .unwrap_or(false);

                    if animating {
                        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == WM_QUIT {
                                break 'main_loop;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let cur_ptr =
                            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
                        if cur_ptr.is_null() {
                            break 'main_loop;
                        }
                        app::run_pending_modal_action(hwnd, cur_ptr);

                        let cur_ptr =
                            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
                        if cur_ptr.is_null() {
                            break 'main_loop;
                        }
                        if !IsIconic(hwnd).as_bool() {
                            if let Ok(mut a) = (*cur_ptr).try_borrow_mut() {
                                a.step_vsync_frame();
                            }
                        }
                    } else {
                        // GetMessageW 返回 -1 表示错误，必须判 .0 > 0
                        let gm = GetMessageW(&mut msg, HWND::default(), 0, 0);
                        if gm.0 <= 0 {
                            break 'main_loop;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            Err(err) => {
                show_message_box(
                    hwnd,
                    "初始化失败",
                    &format!("Direct3D 11 / Direct2D 图形设备初始化失败：{err}"),
                    MB_OK | MB_ICONERROR,
                );
            }
        }

        if com_ok {
            CoUninitialize();
        }
    }
}
