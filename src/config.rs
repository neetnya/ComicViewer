use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

/// 支持的图片扩展名（小写，含点）。
pub const IMAGE_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".gif", ".bmp", ".webp", ".tif", ".tiff", ".ico", ".wmf", ".emf",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewMode {
    Comic,
    Image,
}

impl Default for ViewMode {
    fn default() -> Self {
        Self::Comic
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageFitMode {
    FitWindow,
    FitWidth,
    ActualSize,
}

impl Default for ImageFitMode {
    fn default() -> Self {
        Self::FitWindow
    }
}

/// 应用配置（PascalCase 字段与既有 config.json 保持完全兼容）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AppConfig {
    pub mode: ViewMode,
    pub comic_width_ratio: f64,
    pub start_fullscreen: bool,
    pub scroll_step_pixels: f64,
    pub preload_up_count: i32,
    pub preload_down_count: i32,
    pub comic_page_gap: f64,
    pub auto_scroll_speed: f64,
    pub background_color: String,
    pub truncate_before_start_file: bool,
    pub confirm_before_delete: bool,
    pub dual_page_mode: bool,
    pub right_to_left: bool,
    pub fit_mode: ImageFitMode,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mode: ViewMode::Comic,
            comic_width_ratio: 0.75,
            start_fullscreen: true,
            scroll_step_pixels: 300.0,
            preload_up_count: 2,
            preload_down_count: 5,
            comic_page_gap: 4.0,
            auto_scroll_speed: 180.0,
            background_color: "#1a1a1a".to_string(),
            truncate_before_start_file: false,
            confirm_before_delete: false,
            dual_page_mode: false,
            right_to_left: false,
            fit_mode: ImageFitMode::FitWindow,
        }
    }
}

impl AppConfig {
    /// 校验并修正越界或非法配置值。
    pub fn sanitize(&mut self) {
        if !self.comic_width_ratio.is_finite() {
            self.comic_width_ratio = 0.75;
        }
        self.comic_width_ratio = self.comic_width_ratio.clamp(0.1, 1.0);

        if !self.scroll_step_pixels.is_finite() {
            self.scroll_step_pixels = 300.0;
        }
        self.scroll_step_pixels = self.scroll_step_pixels.clamp(50.0, 5000.0);

        self.preload_up_count = self.preload_up_count.clamp(0, 50);
        self.preload_down_count = self.preload_down_count.clamp(0, 50);

        if !self.comic_page_gap.is_finite() {
            self.comic_page_gap = 4.0;
        }
        self.comic_page_gap = self.comic_page_gap.clamp(0.0, 40.0);

        if !self.auto_scroll_speed.is_finite() {
            self.auto_scroll_speed = 180.0;
        }
        self.auto_scroll_speed = self.auto_scroll_speed.clamp(20.0, 3000.0);

        if crate::win32_helpers::parse_hex_color(&self.background_color).is_none() {
            self.background_color = "#1a1a1a".to_string();
        }
    }
}

/// 便携配置文件路径：exe 同目录下 config.json。
pub fn portable_config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("config.json"))
}

/// 只读目录回退路径：%LocalAppData%\ComicViewer\config.json。
pub fn fallback_config_path() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local_app_data).join("ComicViewer").join("config.json"))
}

fn is_file_writable(path: &Path) -> bool {
    OpenOptions::new().write(true).open(path).is_ok()
}

fn try_load_from(path: &Path) -> Option<AppConfig> {
    let json = fs::read_to_string(path).ok()?;
    let mut cfg: AppConfig = serde_json::from_str(&json).ok()?;
    cfg.sanitize();
    Some(cfg)
}

/// 加载配置：
/// - 若便携 config.json 存在且只读、而 LocalAppData 已有用户保存的配置，则优先读 LocalAppData；
/// - 否则优先读便携 config.json，损坏或读取失败时回退 LocalAppData。
pub fn load_config() -> AppConfig {
    let portable = portable_config_path().filter(|p| p.exists());
    let fallback = fallback_config_path().filter(|p| p.exists());

    if let (Some(ref p), Some(ref f)) = (&portable, &fallback) {
        if !is_file_writable(p) {
            if let Some(cfg) = try_load_from(f) {
                return cfg;
            }
        }
    }

    if let Some(ref p) = portable {
        if let Some(cfg) = try_load_from(p) {
            return cfg;
        }
    }

    if let Some(ref f) = fallback {
        if let Some(cfg) = try_load_from(f) {
            return cfg;
        }
    }

    AppConfig::default()
}

/// 原子写入配置文件（先写临时文件再替换，避免异常退出截断损坏 config.json）。
fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, content)?;
    if fs::rename(&tmp, path).is_err() {
        // Windows 上目标文件已存在时 rename 可能失败，回退覆写并清理临时文件
        let res = fs::write(path, content);
        let _ = fs::remove_file(&tmp);
        return res;
    }
    Ok(())
}

/// 保存配置：优先原子写入 exe 同目录，无写权限时自动回退到 LocalAppData。
pub fn save_config(config: &mut AppConfig) {
    config.sanitize();
    let Ok(json) = serde_json::to_string_pretty(config) else {
        return;
    };

    if let Some(portable) = portable_config_path() {
        if atomic_write(&portable, &json).is_ok() {
            return;
        }
    }

    if let Some(fallback) = fallback_config_path() {
        if let Some(parent) = fallback.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = atomic_write(&fallback, &json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_json_matches_pascal_case_schema() {
        let json = r##"{
            "Mode": "Image",
            "ComicWidthRatio": 0.85,
            "StartFullscreen": false,
            "ScrollStepPixels": 450,
            "PreloadUpCount": 3,
            "PreloadDownCount": 8,
            "ComicPageGap": 6,
            "AutoScrollSpeed": 240,
            "BackgroundColor": "#1b1f26",
            "TruncateBeforeStartFile": true,
            "ConfirmBeforeDelete": true,
            "DualPageMode": true,
            "RightToLeft": true,
            "FitMode": "FitWidth"
        }"##;

        let mut cfg: AppConfig = serde_json::from_str(json).expect("deserialize json");
        cfg.sanitize();
        assert_eq!(cfg.mode, ViewMode::Image);
        assert!((cfg.comic_width_ratio - 0.85).abs() < 1e-6);
        assert!(!cfg.start_fullscreen);
        assert_eq!(cfg.preload_up_count, 3);
        assert_eq!(cfg.preload_down_count, 8);
        assert_eq!(cfg.fit_mode, ImageFitMode::FitWidth);
        assert!(cfg.dual_page_mode && cfg.right_to_left);
    }

    #[test]
    fn config_sanitize_clamps_invalid_values() {
        let mut cfg = AppConfig {
            comic_width_ratio: f64::NAN,
            scroll_step_pixels: 99999.0,
            preload_up_count: -5,
            preload_down_count: 100,
            comic_page_gap: -2.0,
            auto_scroll_speed: 5.0,
            background_color: "#深灰".to_string(),
            ..Default::default()
        };
        cfg.sanitize();
        assert!((cfg.comic_width_ratio - 0.75).abs() < 1e-6);
        assert!((cfg.scroll_step_pixels - 5000.0).abs() < 1e-6);
        assert_eq!(cfg.preload_up_count, 0);
        assert_eq!(cfg.preload_down_count, 50);
        assert!((cfg.comic_page_gap - 0.0).abs() < 1e-6);
        assert!((cfg.auto_scroll_speed - 20.0).abs() < 1e-6);
        assert_eq!(cfg.background_color, "#1a1a1a");
    }
}
