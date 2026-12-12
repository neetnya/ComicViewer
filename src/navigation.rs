use std::cmp::Ordering;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDrives, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_SYSTEM,
};
use windows::Win32::UI::Shell::StrCmpLogicalW;

use crate::config::IMAGE_EXTENSIONS;
use crate::win32_helpers::{os_to_wide, to_wide};

const DRIVE_UNKNOWN: u32 = 0;
const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;

/// 零堆分配判断路径是否为支持的图片扩展名（大小写不敏感）。
pub fn is_image_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    IMAGE_EXTENSIONS
        .iter()
        .any(|&e| ext.eq_ignore_ascii_case(&e[1..]))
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
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 || (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        let file_name = entry.file_name();
        if !is_image_file(Path::new(&file_name)) {
            continue;
        }
        let key = os_to_wide(&file_name);
        items.push((entry.path(), key));
    }

    sort_by_natural_key(&mut items);
    items.into_iter().map(|(p, _)| p).collect()
}

/// 统计文件夹内图片数量（不递归、不排序、零路径分配），供侧栏显示张数。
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
        let name = entry.file_name();
        if is_image_file(Path::new(&name)) {
            count += 1;
        }
    }
    count
}

/// 判断目录内是否至少包含 1 张非隐藏图片（遇第一张即提前返回，极速跳过空目录）。
pub fn has_any_image(folder: &Path) -> bool {
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 || (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
            continue;
        }
        if is_image_file(Path::new(&entry.file_name())) {
            return true;
        }
    }
    false
}

/// 获取所有可用磁盘根目录（用 GetDriveTypeW 避开离线网络盘/空光驱的数十秒阻塞）。
pub fn list_logical_drives() -> Vec<PathBuf> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u32 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root_str = format!("{letter}:\\");
            let w_root = to_wide(&root_str);
            let dtype = unsafe { GetDriveTypeW(PCWSTR(w_root.as_ptr())) };
            if dtype == DRIVE_UNKNOWN || dtype == DRIVE_NO_ROOT_DIR {
                continue;
            }
            // 对离线网络盘或光驱不调用阻塞式 exists()，直接列入供用户按需双击访问
            let root = PathBuf::from(root_str);
            if dtype == DRIVE_REMOTE || dtype == DRIVE_CDROM || root.exists() {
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

/// 查找下一个或上一个**包含图片**的同级文件夹，自动跳过空目录防止翻本卡死。
pub fn find_adjacent_non_empty_sibling(current_folder: &Path, next: bool) -> Option<PathBuf> {
    let siblings = list_sibling_folders(current_folder);
    let idx = siblings
        .iter()
        .position(|p| paths_equal_ci(p, current_folder))?;

    if next {
        siblings
            .iter()
            .skip(idx + 1)
            .find(|p| has_any_image(p))
            .cloned()
    } else {
        siblings[..idx]
            .iter()
            .rev()
            .find(|p| has_any_image(p))
            .cloned()
    }
}

fn normalize_path_for_cmp(p: &Path) -> String {
    let mut s = p.to_string_lossy().replace('/', "\\");
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    // 去掉非盘符根目录的末尾反斜杠（保留 "C:\"）
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

/// Windows 路径大小写不敏感比较（统一分隔符并忽略非根目录的尾部斜杠）。
pub fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    let na = normalize_path_for_cmp(a);
    let nb = normalize_path_for_cmp(b);
    na.eq_ignore_ascii_case(&nb)
}

/// 获取用于标题栏/侧栏显示的文件夹名（兼容 `C:\` 根目录与尾部斜杠）。
pub fn display_name(path: &Path) -> String {
    let norm = normalize_path_for_cmp(path);
    if norm.len() == 3 && norm.ends_with(":\\") {
        return norm;
    }
    Path::new(&norm)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or(norm)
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
        assert_eq!(
            sorted,
            vec!["page_1.jpg", "page_2.jpg", "page_10.jpg", "page_20.jpg"]
        );
    }

    #[test]
    fn image_extension_and_path_normalization_work() {
        assert!(is_image_file(Path::new("a/b/01.WEBP")));
        assert!(is_gif_path(Path::new("anim.GiF")));
        assert!(!is_image_file(Path::new("readme.txt")));
        assert_eq!(display_name(Path::new("C:\\")), "C:\\");
        assert_eq!(display_name(Path::new("D:\\Comics\\Vol1\\")), "Vol1");
        assert!(paths_equal_ci(
            Path::new(r"D:\Comics\Vol1\"),
            Path::new("d:/comics/vol1")
        ));
    }
}
