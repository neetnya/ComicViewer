use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICBitmapTransformFlipHorizontal,
    WICBitmapTransformFlipVertical, WICBitmapTransformOptions, WICBitmapTransformRotate180,
    WICBitmapTransformRotate270, WICBitmapTransformRotate90, WICDecodeMetadataCacheOnLoad,
};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::header_probe::{
    parse_jpeg_exif_orientation, probe_file_exif_orientation, with_thread_wic_factory,
};
use crate::win32_helpers::os_to_wide;

/// 单张图片解码像素字节硬上限（256 MiB），防止畸形文件头触发 OOM Abort。
const MAX_DECODED_BYTES: usize = 256 * 1024 * 1024;
/// Direct2D 11 常见最大纹理边长上限（避免超长韩漫/条漫创建 GPU 纹理失败变成灰块）。
const MAX_TEXTURE_DIM: u32 = 16384;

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

fn try_alloc_zeroed(len: usize) -> Option<Vec<u8>> {
    if len == 0 || len > MAX_DECODED_BYTES {
        return None;
    }
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, 0);
    Some(v)
}

fn checked_rgba_bytes(w: u32, h: u32) -> Option<usize> {
    let bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if bytes == 0 || bytes > MAX_DECODED_BYTES {
        None
    } else {
        Some(bytes)
    }
}

/// 根据目标最大宽度与 GPU 最大边长上限计算缩放后尺寸。
fn compute_target_dims(w: u32, h: u32, max_width: u32) -> (u32, u32) {
    let mut scale = 1.0f64;
    if max_width > 0 && w > max_width {
        scale = scale.min(max_width as f64 / w as f64);
    }
    if w > MAX_TEXTURE_DIM {
        scale = scale.min(MAX_TEXTURE_DIM as f64 / w as f64);
    }
    if h > MAX_TEXTURE_DIM {
        scale = scale.min(MAX_TEXTURE_DIM as f64 / h as f64);
    }
    if scale >= 1.0 {
        (w, h)
    } else {
        (
            ((w as f64 * scale).round() as u32).clamp(1, MAX_TEXTURE_DIM),
            ((h as f64 * scale).round() as u32).clamp(1, MAX_TEXTURE_DIM),
        )
    }
}

/// 解码静态图片为预乘 BGRA32；若超过 `max_width` 或 GPU 最大纹理边长，则使用高质量可分离面积滤波降采样。
/// 先嗅探前 16 字节：JPEG/PNG/WebP 走纯 Rust SIMD 解码，其余（BMP/TIFF/ICO/WMF/EMF）直通 WIC 避免双重读盘。
pub fn decode_image(path: &Path, max_width: u32) -> Option<DecodedImage> {
    let mut magic = [0u8; 16];
    let n = {
        let mut f = File::open(path).ok()?;
        f.read(&mut magic).ok()?
    };
    if n < 4 {
        return None;
    }

    let is_jpeg = magic[0] == 0xFF && magic[1] == 0xD8;
    let is_png = n >= 8 && &magic[0..8] == b"\x89PNG\r\n\x1a\n";
    let is_webp = n >= 12 && &magic[0..4] == b"RIFF" && &magic[8..12] == b"WEBP";

    if is_jpeg || is_png || is_webp {
        let data = fs::read(path).ok()?;
        let decoded = if is_jpeg {
            decode_jpeg_simd(&data, max_width)
        } else if is_png {
            decode_png(&data, max_width)
        } else {
            decode_webp(&data, max_width)
        };
        if let Some(img) = decoded {
            return Some(img);
        }
        // 释放 data 后再回退 WIC，避免同时占用双倍内存
        drop(data);
    }

    decode_via_wic(path, max_width)
}

fn decode_jpeg_simd(data: &[u8], max_width: u32) -> Option<DecodedImage> {
    let orientation = parse_jpeg_exif_orientation(data);
    // 请求 ColorSpace::RGBA 才能触发 zune-jpeg 0.4 的 AVX2 YCbCr SIMD 与 CMYK/YCCK 路径！
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(65535)
        .set_max_height(65535);
    let mut decoder = JpegDecoder::new_with_options(data, options);
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let w = info.width as u32;
    let h = info.height as u32;
    checked_rgba_bytes(w, h)?;

    let raw = decoder.decode().ok()?;
    let out_cs = decoder.get_output_colorspace()?;
    let mut bgra = match out_cs {
        ColorSpace::Luma => {
            if raw.len() < (w as usize) * (h as usize) {
                return None;
            }
            gray_to_bgra(&raw[..(w as usize) * (h as usize)])?
        }
        ColorSpace::RGBA => {
            let expected = (w as usize) * (h as usize) * 4;
            if raw.len() < expected {
                return None;
            }
            let mut buf = raw;
            buf.truncate(expected);
            // 原地 RGBA -> BGRA（JPEG 不透明，零额外分配）
            swap_rb_opaque_in_place(&mut buf);
            buf
        }
        ColorSpace::RGB => {
            let expected = (w as usize) * (h as usize) * 3;
            if raw.len() < expected {
                return None;
            }
            rgb_to_bgra(&raw[..expected])?
        }
        _ => return None,
    };

    let swapped = matches!(orientation, 5 | 6 | 7 | 8);
    let (orig_w, orig_h) = if swapped { (h, w) } else { (w, h) };
    let (target_orig_w, target_orig_h) = compute_target_dims(orig_w, orig_h, max_width);
    let (pre_w, pre_h) = if swapped {
        (target_orig_h, target_orig_w)
    } else {
        (target_orig_w, target_orig_h)
    };

    let (mut cur_w, mut cur_h) = (w, h);
    if pre_w < cur_w || pre_h < cur_h {
        bgra = downscale_bgra_separable(&bgra, cur_w, cur_h, pre_w, pre_h)?;
        cur_w = pre_w;
        cur_h = pre_h;
    }

    let (final_w, final_h, final_pixels) =
        apply_exif_orientation(bgra, cur_w, cur_h, orientation)?;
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
    let info_hdr = reader.info();
    let w = info_hdr.width;
    let h = info_hdr.height;
    checked_rgba_bytes(w, h)?;
    let out_bytes = reader.output_buffer_size();
    let mut raw = try_alloc_zeroed(out_bytes)?;
    let frame = reader.next_frame(&mut raw).ok()?;
    let buf_size = frame.buffer_size();

    let bgra = match frame.color_type {
        png::ColorType::Rgba => {
            raw.truncate(buf_size);
            rgba_to_premul_bgra_in_place(&mut raw);
            raw
        }
        png::ColorType::Rgb => rgb_to_bgra(&raw[..buf_size])?,
        png::ColorType::Grayscale => gray_to_bgra(&raw[..buf_size])?,
        png::ColorType::GrayscaleAlpha => gray_alpha_to_premul_bgra(&raw[..buf_size])?,
        _ => return None,
    };

    finalize_decoded(bgra, frame.width, frame.height, max_width)
}

fn decode_webp(data: &[u8], max_width: u32) -> Option<DecodedImage> {
    let mut decoder = image_webp::WebPDecoder::new(Cursor::new(data)).ok()?;
    let (w, h) = decoder.dimensions();
    checked_rgba_bytes(w, h)?;
    let out_size = decoder.output_buffer_size()?;
    let mut raw = try_alloc_zeroed(out_size)?;
    decoder.read_image(&mut raw).ok()?;

    let bgra = if decoder.has_alpha() {
        rgba_to_premul_bgra_in_place(&mut raw);
        raw
    } else {
        rgb_to_bgra(&raw)?
    };
    finalize_decoded(bgra, w, h, max_width)
}

fn finalize_decoded(bgra: Vec<u8>, w: u32, h: u32, max_width: u32) -> Option<DecodedImage> {
    let (tw, th) = compute_target_dims(w, h, max_width);
    if tw < w || th < h {
        let scaled = downscale_bgra_separable(&bgra, w, h, tw, th)?;
        Some(DecodedImage {
            width: tw,
            height: th,
            orig_width: w,
            orig_height: h,
            premul_bgra: scaled,
        })
    } else {
        Some(DecodedImage {
            width: w,
            height: h,
            orig_width: w,
            orig_height: h,
            premul_bgra: bgra,
        })
    }
}

fn wic_transform_for_exif(orientation: u16) -> Option<WICBitmapTransformOptions> {
    match orientation {
        2 => Some(WICBitmapTransformFlipHorizontal),
        3 => Some(WICBitmapTransformRotate180),
        4 => Some(WICBitmapTransformFlipVertical),
        5 => Some(WICBitmapTransformOptions(
            WICBitmapTransformRotate90.0 | WICBitmapTransformFlipHorizontal.0,
        )),
        6 => Some(WICBitmapTransformRotate90),
        7 => Some(WICBitmapTransformOptions(
            WICBitmapTransformRotate270.0 | WICBitmapTransformFlipHorizontal.0,
        )),
        8 => Some(WICBitmapTransformRotate270),
        _ => None,
    }
}

fn decode_via_wic(path: &Path, max_width: u32) -> Option<DecodedImage> {
    let orientation = probe_file_exif_orientation(path);
    with_thread_wic_factory(|factory| unsafe {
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
        let mut raw_w = 0u32;
        let mut raw_h = 0u32;
        frame.GetSize(&mut raw_w, &mut raw_h).ok()?;
        if raw_w == 0 || raw_h == 0 {
            return None;
        }

        let mut source: IWICBitmapSource = frame.into();
        let (orig_w, orig_h) = if let Some(xform) = wic_transform_for_exif(orientation) {
            let rotator = factory.CreateBitmapFlipRotator().ok()?;
            rotator.Initialize(&source, xform).ok()?;
            let mut rw = 0u32;
            let mut rh = 0u32;
            rotator.GetSize(&mut rw, &mut rh).ok()?;
            source = rotator.into();
            (rw, rh)
        } else {
            (raw_w, raw_h)
        };

        let (target_w, target_h) = compute_target_dims(orig_w, orig_h, max_width);
        let total = checked_rgba_bytes(target_w, target_h)?;

        if target_w < orig_w || target_h < orig_h {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&source, target_w, target_h, WICBitmapInterpolationModeFant)
                .ok()?;
            source = scaler.into();
        }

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
        let mut buf = try_alloc_zeroed(total)?;
        converter.CopyPixels(std::ptr::null(), stride, &mut buf).ok()?;

        Some(DecodedImage {
            width: target_w,
            height: target_h,
            orig_width: orig_w,
            orig_height: orig_h,
            premul_bgra: buf,
        })
    })
}

#[inline]
fn mul_div255(c: u8, a: u8) -> u8 {
    let t = (c as u32) * (a as u32) + 128;
    ((t + (t >> 8)) >> 8) as u8
}

fn swap_rb_opaque_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
}

/// 原地 RGBA -> 预乘 BGRA32（零额外堆分配，无除法）。
fn rgba_to_premul_bgra_in_place(buf: &mut [u8]) {
    for px in buf.chunks_exact_mut(4) {
        let r = px[0];
        let g = px[1];
        let b = px[2];
        let a = px[3];
        if a == 255 {
            px[0] = b;
            px[1] = g;
            px[2] = r;
        } else if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            px[0] = mul_div255(b, a);
            px[1] = mul_div255(g, a);
            px[2] = mul_div255(r, a);
        }
    }
}

fn rgb_to_bgra(src: &[u8]) -> Option<Vec<u8>> {
    let px_count = src.len() / 3;
    let mut out = try_alloc_zeroed(px_count.checked_mul(4)?)?;
    for (s, d) in src.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
    Some(out)
}

fn gray_to_bgra(src: &[u8]) -> Option<Vec<u8>> {
    let mut out = try_alloc_zeroed(src.len().checked_mul(4)?)?;
    for (&g, d) in src.iter().zip(out.chunks_exact_mut(4)) {
        d[0] = g;
        d[1] = g;
        d[2] = g;
        d[3] = 255;
    }
    Some(out)
}

fn gray_alpha_to_premul_bgra(src: &[u8]) -> Option<Vec<u8>> {
    let px_count = src.len() / 2;
    let mut out = try_alloc_zeroed(px_count.checked_mul(4)?)?;
    for (s, d) in src.chunks_exact(2).zip(out.chunks_exact_mut(4)) {
        let g = mul_div255(s[0], s[1]);
        d[0] = g;
        d[1] = g;
        d[2] = g;
        d[3] = s[1];
    }
    Some(out)
}

/// 两遍可分离分数面积滤波降采样（L1 缓存友好、非整数缩放比例下无漫画网点摩尔纹阶梯锯齿）。
fn downscale_bgra_separable(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Option<Vec<u8>> {
    let sw_u = sw as usize;
    let sh_u = sh as usize;
    let dw_u = dw as usize;
    let dh_u = dh as usize;

    let mut dst = try_alloc_zeroed(checked_rgba_bytes(dw, dh)?)?;
    // 水平预计算每个目标列的源区间与定点数权重（总权重 = 65536）
    let mut x_spans: Vec<(usize, Vec<(usize, u32)>)> = Vec::with_capacity(dw_u);
    let scale_x = sw_u as f64 / dw_u as f64;
    for dx in 0..dw_u {
        let fx0 = dx as f64 * scale_x;
        let fx1 = ((dx + 1) as f64 * scale_x).min(sw_u as f64);
        let ix0 = fx0.floor() as usize;
        let ix1 = (fx1.ceil() as usize).min(sw_u).max(ix0 + 1);
        let span_len = (fx1 - fx0).max(1e-9);
        let mut weights = Vec::with_capacity(ix1 - ix0);
        let mut w_sum = 0u32;
        for sx in ix0..ix1 {
            let cov = ((sx + 1) as f64).min(fx1) - (sx as f64).max(fx0);
            let w = ((cov / span_len) * 65536.0).round() as u32;
            if w > 0 {
                weights.push((sx * 4, w));
                w_sum += w;
            }
        }
        if let Some(last) = weights.last_mut() {
            if w_sum != 65536 {
                last.1 = last.1.saturating_add_signed(65536i32 - w_sum as i32);
            }
        }
        x_spans.push((dx * 4, weights));
    }

    // 复用临时水平行缓冲（dw * 4），边算水平边累加到目标垂直行（零整图中间缓冲）
    let mut horiz_row = vec![0u32; dw_u * 4];
    let mut acc_row = vec![0u64; dw_u * 4];
    let scale_y = sh_u as f64 / dh_u as f64;

    for dy in 0..dh_u {
        let fy0 = dy as f64 * scale_y;
        let fy1 = ((dy + 1) as f64 * scale_y).min(sh_u as f64);
        let iy0 = fy0.floor() as usize;
        let iy1 = (fy1.ceil() as usize).min(sh_u).max(iy0 + 1);
        let span_y = (fy1 - fy0).max(1e-9);

        acc_row.fill(0);
        let mut wy_total = 0u64;

        for sy in iy0..iy1 {
            let cov = ((sy + 1) as f64).min(fy1) - (sy as f64).max(fy0);
            let wy = ((cov / span_y) * 65536.0).round() as u64;
            if wy == 0 {
                continue;
            }
            wy_total += wy;
            let src_row = &src[sy * sw_u * 4..(sy + 1) * sw_u * 4];

            // 水平 Pass：按行连续访问 src_row（L1 命中率接近 100%）
            for (dst_off, weights) in &x_spans {
                let mut b = 0u32;
                let mut g = 0u32;
                let mut r = 0u32;
                let mut a = 0u32;
                for &(so, wx) in weights {
                    b += src_row[so] as u32 * wx;
                    g += src_row[so + 1] as u32 * wx;
                    r += src_row[so + 2] as u32 * wx;
                    a += src_row[so + 3] as u32 * wx;
                }
                horiz_row[*dst_off] = (b + 32768) >> 16;
                horiz_row[*dst_off + 1] = (g + 32768) >> 16;
                horiz_row[*dst_off + 2] = (r + 32768) >> 16;
                horiz_row[*dst_off + 3] = (a + 32768) >> 16;
            }

            // 垂直累加
            for (acc, &hval) in acc_row.iter_mut().zip(horiz_row.iter()) {
                *acc += (hval as u64) * wy;
            }
        }

        let half = wy_total >> 1;
        let dst_row = &mut dst[dy * dw_u * 4..(dy + 1) * dw_u * 4];
        if wy_total > 0 {
            for (out_byte, &acc) in dst_row.iter_mut().zip(acc_row.iter()) {
                *out_byte = ((acc + half) / wy_total).min(255) as u8;
            }
        }
    }

    Some(dst)
}

/// 根据 EXIF Orientation (1..=8) 变换 BGRA32；2/3/4 原地翻转省掉整图拷贝，5/6/7/8 转置。
fn apply_exif_orientation(
    mut src: Vec<u8>,
    w: u32,
    h: u32,
    orientation: u16,
) -> Option<(u32, u32, Vec<u8>)> {
    if orientation <= 1 || orientation > 8 {
        return Some((w, h, src));
    }
    let wu = w as usize;
    let hu = h as usize;

    match orientation {
        2 => {
            // 水平镜像（原地）
            for y in 0..hu {
                let row = &mut src[y * wu * 4..(y + 1) * wu * 4];
                for x in 0..(wu / 2) {
                    let a = x * 4;
                    let b = (wu - 1 - x) * 4;
                    for c in 0..4 {
                        row.swap(a + c, b + c);
                    }
                }
            }
            Some((w, h, src))
        }
        3 => {
            // 旋转 180°（原地按像素首尾交换）
            let total_px = wu * hu;
            for i in 0..(total_px / 2) {
                let a = i * 4;
                let b = (total_px - 1 - i) * 4;
                for c in 0..4 {
                    src.swap(a + c, b + c);
                }
            }
            Some((w, h, src))
        }
        4 => {
            // 垂直镜像（原地按行首尾交换）
            let row_bytes = wu * 4;
            for y in 0..(hu / 2) {
                let (top, bot) = src.split_at_mut((hu - 1 - y) * row_bytes);
                top[y * row_bytes..(y + 1) * row_bytes].swap_with_slice(&mut bot[..row_bytes]);
            }
            Some((w, h, src))
        }
        _ => {
            // 5/6/7/8：宽高互换
            let (nw, nh) = (hu, wu);
            let mut dst = try_alloc_zeroed(checked_rgba_bytes(nw as u32, nh as u32)?)?;
            for y in 0..hu {
                for x in 0..wu {
                    let (dx, dy) = match orientation {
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
            Some((nw as u32, nh as u32, dst))
        }
    }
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
        assert_eq!(
            (full.width, full.height, full.orig_width, full.orig_height),
            (8, 4, 8, 4)
        );
        // 预乘 BGRA：R = (200 * 128 + 127) / 255 = 100
        assert_eq!(full.premul_bgra[0], 0);
        assert_eq!(full.premul_bgra[1], 0);
        assert_eq!(full.premul_bgra[2], 100);
        assert_eq!(full.premul_bgra[3], 128);

        let scaled = decode_image(&tmp, 4).expect("decode scaled png");
        assert_eq!(
            (
                scaled.width,
                scaled.height,
                scaled.orig_width,
                scaled.orig_height
            ),
            (4, 2, 8, 4)
        );
        assert_eq!(scaled.premul_bgra[2], 100);
        assert_eq!(scaled.premul_bgra[3], 128);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn exif_orientation_6_and_3_rotate_correctly() {
        // 2x1 图：[红, 蓝] 顺时针旋转 90° 后变为 1x2：[红; 蓝]
        let src = vec![0, 0, 255, 255, 255, 0, 0, 255];
        let (nw, nh, dst) = apply_exif_orientation(src.clone(), 2, 1, 6).unwrap();
        assert_eq!((nw, nh), (1, 2));
        assert_eq!(&dst[0..4], &[0, 0, 255, 255]);
        assert_eq!(&dst[4..8], &[255, 0, 0, 255]);

        // 旋转 180°（原地）：[红, 蓝] -> [蓝, 红]
        let (nw3, nh3, dst3) = apply_exif_orientation(src, 2, 1, 3).unwrap();
        assert_eq!((nw3, nh3), (2, 1));
        assert_eq!(&dst3[0..4], &[255, 0, 0, 255]);
        assert_eq!(&dst3[4..8], &[0, 0, 255, 255]);
    }
}
