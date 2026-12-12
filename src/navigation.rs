use std::cmp::Ordering;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    GetLogicalDrives, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
};
use windows::Win32::UI::Shell::StrCmpLogicalW;

use crate::config::IMAGE_EXTENSIONS;
use crate::win32_helpers::os_to_wide;

/// 判断路径是否为支持的图片扩展名（大小写不敏感）。
pub fn is_image_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = format!(".{}", ext.to_ascii_lowercase());
    IMAGE_EXTENSIONS.contains(&lower.as_str())
}

pub fn is_gif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}

/// 列出指定文件夹下所有非隐藏图片，按 Windows 资源管理器自然顺序排序。
pub fn list_images(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };

    let mut items: Vec<(PathBuf, Vec<u16>)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
            continue;
        }
        if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        let path = entry.path();
        if !is_image_file(&path) {
            continue;
        }
        let key = os_to_wide(&entry.file_name());
        items.push((path, key));
    }

    sort_by_natural_key(&mut items);
    items.into_iter().map(|(p, _)| p).collect()
}

/// 统计文件夹内图片数量（不递归、不排序），供侧栏显示张数。
pub fn count_images(folder: &Path) -> usize {
    let Ok(entries) = fs::read_dir(folder) else {
        return 0;
    };

    let mut count = 0usize;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 || (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        if is_image_file(&entry.path()) {
            count += 1;
        }
    }
    count
}

/// 获取所有可用磁盘根目录（如 C:\ D:\）。
pub fn list_logical_drives() -> Vec<PathBuf> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root = PathBuf::from(format!("{letter}:\\"));
            if root.exists() {
                drives.push(root);
            }
        }
    }
    drives
}

/// 列出指定文件夹下的子目录（跳过隐藏和系统目录），按自然顺序排序。
pub fn list_subfolders(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };

    let mut items: Vec<(PathBuf, Vec<u16>)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
            continue;
        }
        if (attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0)) != 0 {
            continue;
        }
        let key = os_to_wide(&entry.file_name());
        items.push((entry.path(), key));
    }

    sort_by_natural_key(&mut items);
    items.into_iter().map(|(p, _)| p).collect()
}

/// 获取同级文件夹列表。
pub fn list_sibling_folders(current_folder: &Path) -> Vec<PathBuf> {
    let Some(parent) = current_folder.parent() else {
        return Vec::new();
    };
    list_subfolders(parent)
}

/// 获取下一个同级文件夹。
pub fn get_next_sibling_folder(current_folder: &Path) -> Option<PathBuf> {
    let siblings = list_sibling_folders(current_folder);
    let idx = siblings.iter().position(|p| paths_equal_ci(p, current_folder))?;
    siblings.get(idx + 1).cloned()
}

/// 获取上一个同级文件夹。
pub fn get_prev_sibling_folder(current_folder: &Path) -> Option<PathBuf> {
    let siblings = list_sibling_folders(current_folder);
    let idx = siblings.iter().position(|p| paths_equal_ci(p, current_folder))?;
    if idx > 0 {
        siblings.get(idx - 1).cloned()
    } else {
        None
    }
}

/// 路径大小写不敏感比较（Windows 规范）。
pub fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

/// 获取用于标题栏/侧栏显示的文件夹名（兼容 `C:\` 根目录）。
pub fn display_name(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.len() == 3 && s.ends_with(":\\") {
        return s.into_owned();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| s.into_owned())
}

fn sort_by_natural_key(items: &mut [(PathBuf, Vec<u16>)]) {
    items.sort_by(|a, b| {
        let cmp = unsafe { StrCmpLogicalW(PCWSTR(a.1.as_ptr()), PCWSTR(b.1.as_ptr())) };
        match cmp {
            x if x < 0 => Ordering::Less,
            x if x > 0 => Ordering::Greater,
            _ => Ordering::Equal,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sort_orders_numeric_filenames_like_explorer() {
        let raw = ["page_10.jpg", "page_2.jpg", "page_1.jpg", "page_20.jpg"];
        let mut items: Vec<(PathBuf, Vec<u16>)> = raw
            .iter()
            .map(|s| (PathBuf::from(s), crate::win32_helpers::to_wide(s)))
            .collect();
        sort_by_natural_key(&mut items);
        let sorted: Vec<String> = items
            .into_iter()
            .map(|(p, _)| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(sorted, vec!["page_1.jpg", "page_2.jpg", "page_10.jpg", "page_20.jpg"]);
    }

    #[test]
    fn image_extension_and_display_name_work() {
        assert!(is_image_file(Path::new("a/b/01.WEBP")));
        assert!(is_gif_path(Path::new("anim.GiF")));
        assert!(!is_image_file(Path::new("readme.txt")));
        assert_eq!(display_name(Path::new("C:\\")), "C:\\");
        assert_eq!(display_name(Path::new("D:\\Comics\\Vol1")), "Vol1");
    }
}
