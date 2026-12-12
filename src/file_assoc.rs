use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::Shell::{SHChangeNotify, ShellExecuteW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::config::IMAGE_EXTENSIONS;
use crate::win32_helpers::to_wide;

const PROG_ID: &str = "ComicViewer.Image";
const APP_NAME: &str = "ComicViewer";
const EXE_NAME: &str = "ComicViewer.exe";

fn current_exe_path_string() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| EXE_NAME.to_string())
}

fn set_reg_sz(subkey: &str, name: Option<&str>, value: &str) -> Result<(), String> {
    let w_subkey = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(w_subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if status.is_err() {
        return Err(format!("无法创建注册表项 {subkey}: {:?}", status));
    }

    let w_name = name.map(to_wide);
    let name_ptr = w_name
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let w_val = to_wide(value);
    let bytes = unsafe {
        std::slice::from_raw_parts(
            w_val.as_ptr() as *const u8,
            w_val.len() * std::mem::size_of::<u16>(),
        )
    };

    let set_status = unsafe { RegSetValueExW(hkey, name_ptr, 0, REG_SZ, Some(bytes)) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    if set_status.is_err() {
        return Err(format!("无法写入注册表值 {subkey}: {:?}", set_status));
    }
    Ok(())
}

/// 读取 REG_SZ / REG_EXPAND_SZ 值（直接分配 2 字节对齐的 `Vec<u16>`，消除未对齐强转 UB）。
fn read_reg_sz(subkey: &str, name: Option<&str>) -> Option<String> {
    let w_subkey = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(w_subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status.is_err() {
        return None;
    }

    let w_name = name.map(to_wide);
    let name_ptr = w_name
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());

    let mut val_type = REG_VALUE_TYPE::default();
    let mut byte_len: u32 = 0;
    let query_len = unsafe {
        RegQueryValueExW(
            hkey,
            name_ptr,
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if query_len.is_err()
        || byte_len == 0
        || (val_type != REG_SZ && val_type != REG_EXPAND_SZ)
    {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }

    let u16_cap = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_cap];
    let mut actual_bytes = (u16_cap * 2) as u32;
    let query = unsafe {
        RegQueryValueExW(
            hkey,
            name_ptr,
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut actual_bytes),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    if query.is_err() || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) {
        return None;
    }

    let u16_len = ((actual_bytes as usize) / 2).min(buf.len());
    let u16_slice = &buf[..u16_len];
    let trimmed_len = u16_slice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(u16_slice.len());
    Some(String::from_utf16_lossy(&u16_slice[..trimmed_len]))
}

fn delete_reg_tree(subkey: &str) {
    let w_subkey = to_wide(subkey);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(w_subkey.as_ptr()));
    }
}

fn delete_reg_value(subkey: &str, name: &str) {
    let w_subkey = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(w_subkey.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        )
    };
    if status.is_ok() {
        let w_name = to_wide(name);
        unsafe {
            let _ = RegDeleteValueW(hkey, PCWSTR(w_name.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

/// 注册 HKCU 文件关联并通知 Shell 刷新缓存。
pub fn register() -> Result<(), String> {
    let exe_path = current_exe_path_string();
    let open_cmd = format!("\"{exe_path}\" \"%1\"");
    let icon_val = format!("\"{exe_path}\",0");

    // 1. ProgId
    set_reg_sz(&format!("Software\\Classes\\{PROG_ID}"), None, APP_NAME)?;
    set_reg_sz(
        &format!("Software\\Classes\\{PROG_ID}\\DefaultIcon"),
        None,
        &icon_val,
    )?;
    set_reg_sz(
        &format!("Software\\Classes\\{PROG_ID}\\shell\\open\\command"),
        None,
        &open_cmd,
    )?;

    // 2. 扩展名 -> ProgId
    for ext in IMAGE_EXTENSIONS {
        set_reg_sz(&format!("Software\\Classes\\{ext}"), None, PROG_ID)?;
    }

    // 3. Applications 条目
    let app_key = format!("Software\\Classes\\Applications\\{EXE_NAME}");
    set_reg_sz(&app_key, Some("FriendlyAppName"), APP_NAME)?;
    set_reg_sz(&app_key, Some("ApplicationIcon"), &icon_val)?;
    set_reg_sz(&app_key, Some("NoStartPage"), "")?;
    set_reg_sz(&format!("{app_key}\\shell\\open\\command"), None, &open_cmd)?;
    for ext in IMAGE_EXTENSIONS {
        set_reg_sz(&format!("{app_key}\\SupportedTypes"), Some(ext), "")?;
    }

    // 4. Capabilities
    let caps_key = "Software\\ComicViewer\\Capabilities";
    set_reg_sz(caps_key, Some("ApplicationName"), APP_NAME)?;
    set_reg_sz(
        caps_key,
        Some("ApplicationDescription"),
        "本地漫画 / 图片查看器",
    )?;
    for ext in IMAGE_EXTENSIONS {
        set_reg_sz(&format!("{caps_key}\\FileAssociations"), Some(ext), PROG_ID)?;
    }
    set_reg_sz(
        "Software\\RegisteredApplications",
        Some(APP_NAME),
        caps_key,
    )?;

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    Ok(())
}

/// 从命令行注册表值中提取首个可执行文件路径（支持双引号包裹或空格分隔）。
fn extract_command_exe(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or(rest)
    } else {
        trimmed.split_whitespace().next().unwrap_or(trimmed)
    }
}

/// 返回 `(是否已注册, 路径是否匹配当前 exe)`。
pub fn get_registration_state() -> (bool, bool) {
    let Some(val) = read_reg_sz(
        &format!("Software\\Classes\\{PROG_ID}\\shell\\open\\command"),
        None,
    ) else {
        return (false, false);
    };
    if val.trim().is_empty() {
        return (false, false);
    }
    let registered_exe = extract_command_exe(&val);
    let current = current_exe_path_string();
    let matches = registered_exe.eq_ignore_ascii_case(&current);
    (true, matches)
}

/// 移除本程序写入的文件关联条目。
pub fn unregister() {
    for ext in IMAGE_EXTENSIONS {
        let key = format!("Software\\Classes\\{ext}");
        if read_reg_sz(&key, None).as_deref() == Some(PROG_ID) {
            delete_reg_value(&key, "");
        }
    }
    delete_reg_tree(&format!("Software\\Classes\\{PROG_ID}"));
    delete_reg_tree(&format!("Software\\Classes\\Applications\\{EXE_NAME}"));
    delete_reg_tree("Software\\ComicViewer");
    delete_reg_value("Software\\RegisteredApplications", APP_NAME);

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// 注册并打开 Windows 默认应用设置页。
pub fn register_and_open_settings() -> Result<bool, String> {
    register()?;
    let hinst = unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            w!("ms-settings:defaultapps"),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    Ok((hinst.0 as isize) > 32)
}
