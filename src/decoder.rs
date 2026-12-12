use std::fs;
use std::io::Cursor;
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::header_probe::parse_jpeg_exif_orientation;
use crate::win32_helpers::os_to_wide;

/// 已解码完成的 CPU 端图像（预乘 BGRA32，零转换直接上传 Direct2D 纹理）。
#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// 原始方向校正后的像素宽高（用于 1:1 模式及宽高比计算）
    pub orig_width: u32,
    pub orig_height: u32,
    /// 预乘 BGRA32 像素数据（长度 = width * height * 4）
    pub premul_bgra: Vec<u8>,
}

impl DecodedImage {
    pub fn byte_size(&self) -> usize {
        self.premul_bgra.len()
    }
}

/// 解码静态图片为预乘 BGRA32；若 `max_width > 0` 且图宽超过该值，则在 CPU 端高质量盒式降采样。
/// 优先走纯 Rust SIMD 解码器（zune-jpeg / png / image-webp），异常或冷门格式（BMP/TIFF/ICO/WMF/EMF）自动回退 WIC。
pub fn decode_image(path: &Path, max_width: u32) -> Option<DecodedImage> {
    let data = fs::read(path).ok()?;
    if data.len() < 8 {
        return None;
    }

    // 1. JPEG -> zune-jpeg (AVX2/SSE4 SIMD)
    if data[0] == 0xFF && data[1] == 0xD8 {
        if let Some(img) = decode_jpeg_simd(&data, max_width) {
            return Some(img);
        }
    }

    // 2. PNG -> png crate
    if &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        if let Some(img) = decode_png(&data, max_width) {
            return Some(img);
        }
    }

    // 3. WebP -> image-webp
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if let Some(img) = decode_webp(&data, max_width) {
            return Some(img);
        }
    }

    // 4. 兜底：WIC（BMP / TIFF / ICO / WMF / EMF / CMYK JPEG / 动图首帧等）
    decode_via_wic(path, max_width)
}

fn decode_jpeg_simd(data: &[u8], max_width: u32) -> Option<DecodedImage> {
    let orientation = parse_jpeg_exif_orientation(data);
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = JpegDecoder::new_with_options(data, options);
    let bgra = decoder.decode().ok()?;
    let info = decoder.info()?;
    let w = info.width as u32;
    let h = info.height as u32;
    if w == 0 || h == 0 || bgra.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }

    let (orig_w, orig_h) = if matches!(orientation, 5 | 6 | 7 | 8) {
        (h, w)
    } else {
        (w, h)
    };

    // 先按旋转后宽度计算降采样目标，在旋转前降采样能大幅减少旋转搬运像素数
    let (mut cur_w, mut cur_h, mut pixels) = (w, h, bgra);
    if max_width > 0 && orig_w > max_width {
        let scale = max_width as f64 / orig_w as f64;
        let tw = ((cur_w as f64 * scale).round() as u32).max(1);
        let th = ((cur_h as f64 * scale).round() as u32).max(1);
        if tw < cur_w || th < cur_h {
            pixels = downscale_bgra_box(&pixels, cur_w, cur_h, tw, th);
            cur_w = tw;
            cur_h = th;
        }
    }

    let (final_w, final_h, final_pixels) = apply_exif_orientation(pixels, cur_w, cur_h, orientation);
    Some(DecodedImage {
        width: final_w,
        height: final_h,
        orig_width: orig_w,
        orig_height: orig_h,
        premul_bgra: final_pixels,
    })
}

fn decode_png(data: &[u8], max_width: u32) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut raw = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut raw).ok()?;
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 {
        return None;
    }

    let src = &raw[..info.buffer_size()];
    let bgra = match info.color_type {
        png::ColorType::Rgba => rgba_to_premul_bgra(src),
        png::ColorType::Rgb => rgb_to_bgra(src),
        png::ColorType::Grayscale => gray_to_bgra(src),
        png::ColorType::GrayscaleAlpha => gray_alpha_to_premul_bgra(src),
        _ => return None,
    };

    Some(finalize_decoded(bgra, w, h, max_width))
}

fn decode_webp(data: &[u8], max_width: u32) -> Option<DecodedImage> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(data)).ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let out_size = decoder.output_buffer_size()?;
    let mut raw = vec![0u8; out_size];
    decoder.read_image(&mut raw).ok()?;

    let bgra = if decoder.has_alpha() {
        rgba_to_premul_bgra(&raw)
    } else {
        rgb_to_bgra(&raw)
    };
    Some(finalize_decoded(bgra, w, h, max_width))
}

fn finalize_decoded(bgra: Vec<u8>, w: u32, h: u32, max_width: u32) -> DecodedImage {
    if max_width > 0 && w > max_width {
        let th = ((h as f64 * (max_width as f64 / w as f64)).round() as u32).max(1);
        let scaled = downscale_bgra_box(&bgra, w, h, max_width, th);
        DecodedImage {
            width: max_width,
            height: th,
            orig_width: w,
            orig_height: h,
            premul_bgra: scaled,
        }
    } else {
        DecodedImage {
            width: w,
            height: h,
            orig_width: w,
            orig_height: h,
            premul_bgra: bgra,
        }
    }
}

fn decode_via_wic(path: &Path, max_width: u32) -> Option<DecodedImage> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide = os_to_wide(path.as_os_str());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut orig_w = 0u32;
        let mut orig_h = 0u32;
        frame.GetSize(&mut orig_w, &mut orig_h).ok()?;
        if orig_w == 0 || orig_h == 0 {
            return None;
        }

        let (target_w, target_h, source): (u32, u32, IWICBitmapSource) =
            if max_width > 0 && orig_w > max_width {
                let th = ((orig_h as f64 * (max_width as f64 / orig_w as f64)).round() as u32).max(1);
                let scaler = factory.CreateBitmapScaler().ok()?;
                scaler
                    .Initialize(&frame, max_width, th, WICBitmapInterpolationModeFant)
                    .ok()?;
                (max_width, th, scaler.into())
            } else {
                (orig_w, orig_h, frame.into())
            };

        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let stride = target_w.checked_mul(4)?;
        let total = (stride as usize).checked_mul(target_h as usize)?;
        let mut buf = vec![0u8; total];
        converter.CopyPixels(std::ptr::null(), stride, &mut buf).ok()?;

        Some(DecodedImage {
            width: target_w,
            height: target_h,
            orig_width: orig_w,
            orig_height: orig_h,
            premul_bgra: buf,
        })
    }
}

pub fn rgba_to_premul_bgra(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    for (s, d) in src.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let a = s[3];
        if a == 255 {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        } else if a == 0 {
            d[0] = 0;
            d[1] = 0;
            d[2] = 0;
            d[3] = 0;
        } else {
            let af = a as u32;
            d[0] = ((s[2] as u32 * af + 127) / 255) as u8;
            d[1] = ((s[1] as u32 * af + 127) / 255) as u8;
            d[2] = ((s[0] as u32 * af + 127) / 255) as u8;
            d[3] = a;
        }
    }
    out
}

fn rgb_to_bgra(src: &[u8]) -> Vec<u8> {
    let px_count = src.len() / 3;
    let mut out = vec![0u8; px_count * 4];
    for (s, d) in src.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    out
}

fn gray_to_bgra(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; src.len() * 4];
    for (&g, d) in src.iter().zip(out.chunks_exact_mut(4)) {
        d[0] = g;
        d[1] = g;
        d[2] = g;
        d[3] = 255;
    }
    out
}

fn gray_alpha_to_premul_bgra(src: &[u8]) -> Vec<u8> {
    let px_count = src.len() / 2;
    let mut out = vec![0u8; px_count * 4];
    for (s, d) in src.chunks_exact(2).zip(out.chunks_exact_mut(4)) {
        let g = ((s[0] as u32 * s[1] as u32 + 127) / 255) as u8;
        d[0] = g;
        d[1] = g;
        d[2] = g;
        d[3] = s[1];
    }
    out
}

/// 快速盒式/面积均值降采样（无摩尔纹锯齿，清晰度远优于最近邻，且极易被 LLVM 自动向量化）。
fn downscale_bgra_box(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let dw_u = dw as usize;
    let dh_u = dh as usize;
    let mut dst = vec![0u8; dw_u * dh_u * 4];

    for dy in 0..dh_u {
        let y0 = (dy * sh_u) / dh_u;
        let y1 = (((dy + 1) * sh_u) / dh_u).max(y0 + 1).min(sh_u);
        for dx in 0..dw_u {
            let x0 = (dx * sw_u) / dw_u;
            let x1 = (((dx + 1) * sw_u) / dw_u).max(x0 + 1).min(sw_u);

            let mut b_sum = 0u32;
            let mut g_sum = 0u32;
            let mut r_sum = 0u32;
            let mut a_sum = 0u32;
            let count = ((y1 - y0) * (x1 - x0)) as u32;

            for sy in y0..y1 {
                let row = sy * sw_u * 4;
                for sx in x0..x1 {
                    let i = row + sx * 4;
                    b_sum += src[i] as u32;
                    g_sum += src[i + 1] as u32;
                    r_sum += src[i + 2] as u32;
                    a_sum += src[i + 3] as u32;
                }
            }

            let di = (dy * dw_u + dx) * 4;
            dst[di] = (b_sum / count) as u8;
            dst[di + 1] = (g_sum / count) as u8;
            dst[di + 2] = (r_sum / count) as u8;
            dst[di + 3] = (a_sum / count) as u8;
        }
    }
    dst
}

/// 根据 EXIF Orientation (1..=8) 对 BGRA32 像素做原地或一次拷贝变换。
fn apply_exif_orientation(src: Vec<u8>, w: u32, h: u32, orientation: u16) -> (u32, u32, Vec<u8>) {
    if orientation <= 1 || orientation > 8 {
        return (w, h, src);
    }
    let wu = w as usize;
    let hu = h as usize;
    let (nw, nh) = if matches!(orientation, 5 | 6 | 7 | 8) {
        (hu, wu)
    } else {
        (wu, hu)
    };
    let mut dst = vec![0u8; nw * nh * 4];

    for y in 0..hu {
        for x in 0..wu {
            let (dx, dy) = match orientation {
                2 => (wu - 1 - x, y),
                3 => (wu - 1 - x, hu - 1 - y),
                4 => (x, hu - 1 - y),
                5 => (y, x),
                6 => (hu - 1 - y, x),
                7 => (hu - 1 - y, wu - 1 - x),
                8 => (y, wu - 1 - x),
                _ => (x, y),
            };
            let si = (y * wu + x) * 4;
            let di = (dy * nw + dx) * 4;
            dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }

    (nw as u32, nh as u32, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header_probe::probe_image_size;

    #[test]
    fn decode_and_downscale_png_to_premul_bgra() {
        let tmp = std::env::temp_dir().join("comic_viewer_rust_test.png");
        {
            let file = fs::File::create(&tmp).expect("create temp png");
            let mut enc = png::Encoder::new(file, 8, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("write header");
            // 半透明红色 (R=200, G=0, B=0, A=128)
            let mut rgba = Vec::with_capacity(8 * 4 * 4);
            for _ in 0..(8 * 4) {
                rgba.extend_from_slice(&[200, 0, 0, 128]);
            }
            writer.write_image_data(&rgba).expect("write data");
        }

        assert_eq!(probe_image_size(&tmp), Some((8, 4)));

        let full = decode_image(&tmp, 0).expect("decode full png");
        assert_eq!((full.width, full.height, full.orig_width, full.orig_height), (8, 4, 8, 4));
        // 预乘 BGRA：R = (200 * 128 + 127) / 255 = 100
        assert_eq!(full.premul_bgra[0], 0);
        assert_eq!(full.premul_bgra[1], 0);
        assert_eq!(full.premul_bgra[2], 100);
        assert_eq!(full.premul_bgra[3], 128);

        let scaled = decode_image(&tmp, 4).expect("decode scaled png");
        assert_eq!((scaled.width, scaled.height, scaled.orig_width, scaled.orig_height), (4, 2, 8, 4));

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn exif_orientation_6_rotates_90_cw() {
        // 2x1 图：[红, 蓝] 顺时针旋转 90° 后变为 1x2：[红; 蓝]
        let src = vec![0, 0, 255, 255, 255, 0, 0, 255];
        let (nw, nh, dst) = apply_exif_orientation(src, 2, 1, 6);
        assert_eq!((nw, nh), (1, 2));
        assert_eq!(&dst[0..4], &[0, 0, 255, 255]);
        assert_eq!(&dst[4..8], &[255, 0, 0, 255]);
    }
}
