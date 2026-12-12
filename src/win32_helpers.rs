use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HINSTANCE, HWND};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
    SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    LoadImageW, MessageBoxW, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LR_SHARED, MESSAGEBOX_RESULT,
    MESSAGEBOX_STYLE, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON,
};

/// PE 内嵌主图标组资源 ID（与 `build.rs` 的 `IDI_APP_ICON` 对应）。
pub const IDI_APP_ICON: usize = 1;

/// 按当前 DPI 从可执行文件内嵌资源加载大/小应用图标（任务栏、Alt+Tab 与窗口标题栏）。
pub fn load_app_icons(hinst: HINSTANCE, dpi: u32) -> (HICON, HICON) {
    let dpi = dpi.max(96);
    unsafe {
        let cx_big = GetSystemMetricsForDpi(SM_CXICON, dpi).max(32);
        let cy_big = GetSystemMetricsForDpi(SM_CYICON, dpi).max(32);
        let cx_sm = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        let cy_sm = GetSystemMetricsForDpi(SM_CYSMICON, dpi).max(16);

        let big = LoadImageW(
            hinst,
            PCWSTR(IDI_APP_ICON as *const u16),
            IMAGE_ICON,
            cx_big,
            cy_big,
            LR_DEFAULTCOLOR | LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or_default();

        let small = LoadImageW(
            hinst,
            PCWSTR(IDI_APP_ICON as *const u16),
            IMAGE_ICON,
            cx_sm,
            cy_sm,
            LR_DEFAULTCOLOR | LR_SHARED,
        )
        .map(|h| HICON(h.0))
        .unwrap_or(big);

        (big, small)
    }
}

/// 将 Rust 字符串转换为以 NUL 结尾的 UTF-16 缓冲区。
pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// 将 OsStr 转换为以 NUL 结尾的 UTF-16 缓冲区。
pub fn os_to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// 规范化为绝对路径并剥离 `\\?\` 扩展前缀（兼容 SHFileOperationW 与 explorer.exe）。
pub fn normalize_abs_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    let normalized = abs.canonicalize().unwrap_or(abs);
    let s = normalized.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        normalized
    }
}

/// 解析十六进制颜色（支持 `#RGB`、`#RRGGBB`、`#AARRGGBB`），先检查 ASCII 防止非 ASCII 字节切片 Panic。
pub fn parse_hex_color(input: &str) -> Option<(f32, f32, f32, f32)> {
    let s = input.trim();
    let hex = s.strip_prefix('#')?;
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0))
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some((r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0))
        }
        8 => {
            let a = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let r = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let g = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let b = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some((
                r as f32 / 255.0,
                g as f32 / 255.0,
                b as f32 / 255.0,
                a as f32 / 255.0,
            ))
        }
        _ => None,
    }
}

pub fn d2d_color_from_hex(hex: &str, fallback: D2D1_COLOR_F) -> D2D1_COLOR_F {
    if let Some((r, g, b, a)) = parse_hex_color(hex) {
        D2D1_COLOR_F { r, g, b, a }
    } else {
        fallback
    }
}

pub const fn d2d_rgba(r: u8, g: u8, b: u8, a: u8) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a as f32 / 255.0,
    }
}

/// 将文件移入 Windows 回收站（强制转为绝对路径，防止 SHFileOperationW 对相对路径执行永久删除）。
pub fn recycle_file(path: &Path) -> bool {
    let abs = normalize_abs_path(path);
    if !abs.is_absolute() {
        return false;
    }
    let mut from: Vec<u16> = abs.as_os_str().encode_wide().collect();
    from.push(0);
    from.push(0); // SHFileOperationW 要求双 NUL 结尾

    let mut ops = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };

    unsafe { SHFileOperationW(&mut ops) == 0 && !ops.fAnyOperationsAborted.as_bool() }
}

/// 在资源管理器中选中文件或打开目录（使用 raw_arg 避免 Command::arg 把引号转义为 `\"` 导致 /select 失效）。
pub fn reveal_in_explorer(path: &Path) -> bool {
    let abs = normalize_abs_path(path);
    let display = abs.to_string_lossy();
    if display.contains('"') {
        return false;
    }
    if abs.is_file() {
        let raw = format!("/select,\"{display}\"");
        Command::new("explorer.exe").raw_arg(raw).spawn().is_ok()
    } else if abs.is_dir() {
        Command::new("explorer.exe").arg(&abs).spawn().is_ok()
    } else {
        false
    }
}

/// 复制 UTF-16 文本到系统剪贴板。
pub fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide = to_wide(text);
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return false;
        }
        let _ = EmptyClipboard();

        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return false;
        };

        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }

        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, byte_len);
        let _ = GlobalUnlock(hmem);

        let ok = SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hmem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

/// 将预乘 BGRA32 位图以 CF_DIB 格式复制到系统剪贴板（32bpp 自底向上，兼容绝大多数 Windows 程序）。
pub fn copy_bgra_image_to_clipboard(
    hwnd: HWND,
    width: u32,
    height: u32,
    premul_bgra: &[u8],
) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let Some(row_bytes) = (width as usize).checked_mul(4) else {
        return false;
    };
    let Some(pixel_bytes) = row_bytes.checked_mul(height as usize) else {
        return false;
    };
    let Ok(image_size_u32) = u32::try_from(pixel_bytes) else {
        return false;
    };
    if premul_bgra.len() < pixel_bytes {
        return false;
    }

    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let Some(total_size) = header_size.checked_add(pixel_bytes) else {
        return false;
    };

    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: image_size_u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return false;
        }
        let _ = EmptyClipboard();

        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, total_size) else {
            let _ = CloseClipboard();
            return false;
        };

        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }

        std::ptr::copy_nonoverlapping(
            &header as *const BITMAPINFOHEADER as *const u8,
            ptr,
            header_size,
        );

        let dst_pixels = std::slice::from_raw_parts_mut(ptr.add(header_size), pixel_bytes);
        for y in 0..height as usize {
            let src_row = &premul_bgra[(height as usize - 1 - y) * row_bytes..][..row_bytes];
            let dst_row = &mut dst_pixels[y * row_bytes..][..row_bytes];
            for x in (0..row_bytes).step_by(4) {
                let a = src_row[x + 3];
                if a == 255 || a == 0 {
                    dst_row[x] = src_row[x];
                    dst_row[x + 1] = src_row[x + 1];
                    dst_row[x + 2] = src_row[x + 2];
                    dst_row[x + 3] = a;
                } else {
                    let af = a as u32;
                    dst_row[x] = ((src_row[x] as u32 * 255) / af).min(255) as u8;
                    dst_row[x + 1] = ((src_row[x + 1] as u32 * 255) / af).min(255) as u8;
                    dst_row[x + 2] = ((src_row[x + 2] as u32 * 255) / af).min(255) as u8;
                    dst_row[x + 3] = a;
                }
            }
        }

        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_DIB.0 as u32, HANDLE(hmem.0)).is_ok();
        if !ok {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
        ok
    }
}

pub fn show_message_box(
    hwnd: HWND,
    title: &str,
    message: &str,
    style: MESSAGEBOX_STYLE,
) -> MESSAGEBOX_RESULT {
    let w_title = to_wide(title);
    let w_msg = to_wide(message);
    unsafe { MessageBoxW(hwnd, PCWSTR(w_msg.as_ptr()), PCWSTR(w_title.as_ptr()), style) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_colors_and_rejects_non_ascii_safely() {
        assert_eq!(parse_hex_color("#000000"), Some((0.0, 0.0, 0.0, 1.0)));
        assert_eq!(parse_hex_color("#fff"), Some((1.0, 1.0, 1.0, 1.0)));
        let (r, g, b, a) = parse_hex_color("#80ff0080").unwrap();
        assert!((r - 1.0).abs() < 1e-6);
        assert!((g - 0.0).abs() < 1e-6);
        assert!((b - 128.0 / 255.0).abs() < 1e-4);
        assert!((a - 128.0 / 255.0).abs() < 1e-4);
        assert_eq!(parse_hex_color("invalid"), None);
        // 6 字节 UTF-8 中文不应触发字符边界切片 Panic
        assert_eq!(parse_hex_color("#深灰"), None);
        assert_eq!(parse_hex_color("#灰"), None);
    }
}
