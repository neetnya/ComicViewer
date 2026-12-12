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

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, RECT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    InitCommonControlsEx, ICC_BAR_CLASSES, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DispatchMessageW, GetClientRect, GetMessageW, GetWindowLongPtrW, LoadCursorW,
    PeekMessageW, RegisterClassW, SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_DBLCLKS,
    CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, HMENU, IDC_ARROW, MB_ICONERROR, MB_OK,
    MSG, PM_REMOVE, SW_SHOW, WINDOW_EX_STYLE, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::app::{main_wnd_proc, App};
use crate::win32_helpers::show_message_box;

fn main() {
    unsafe {
        // 1. 开启 Per-Monitor V2 高 DPI 感知（无需额外 .rc manifest 编译工具链即可保证高分屏清晰）
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // 2. 初始化主线程 COM STA（用于文件关联 / Shell / WIC 兼容）与通用控件（设置窗口滑块）
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES | ICC_BAR_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = w!("ComicViewerRustMainWindow");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(main_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("ComicViewer"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            820,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            CoUninitialize();
            return;
        };

        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let phys_w = (rc.right - rc.left).max(1) as u32;
        let phys_h = (rc.bottom - rc.top).max(1) as u32;
        let dpi = GetDpiForWindow(hwnd).max(96) as f32;

        match App::new(hwnd, phys_w, phys_h, dpi) {
            Ok(app) => {
                let app_ptr = Box::into_raw(Box::new(app));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);
                (*app_ptr).on_attached();
                let _ = ShowWindow(hwnd, SW_SHOW);

                let mut msg = MSG::default();
                'main_loop: loop {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
                    let animating = !ptr.is_null() && (*ptr).needs_vsync_loop();

                    if animating {
                        // 硬件 VSync 动画循环：先抽干全部待处理输入消息，再步进物理并 Present(1) 严格锁帧
                        while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == WM_QUIT {
                                break 'main_loop;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        let cur_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
                        if cur_ptr.is_null() {
                            break 'main_loop;
                        }
                        (*cur_ptr).step_vsync_frame();
                    } else {
                        // 静止状态零 CPU 阻塞等待消息
                        if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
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

        CoUninitialize();
    }
}
