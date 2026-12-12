use std::fs::File;
use std::io::Read;
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, IWICImagingFactory, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::win32_helpers::os_to_wide;

/// 超轻量级图片尺寸探测：仅读取文件头（最多 64KB）解析宽高与 EXIF 方向，不解码任何像素。
/// 对 JPEG/PNG/GIF/WebP/BMP 纯 Rust 微秒级解析；TIFF/ICO/WMF/EMF 回退 WIC。
pub fn probe_image_size(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 65536];
    let n = file.read(&mut buf).ok()?;
    if n < 12 {
        return probe_via_wic(path);
    }
    let slice = &buf[..n];

    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if slice.len() >= 24 && &slice[0..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([slice[16], slice[17], slice[18], slice[19]]);
        let h = u32::from_be_bytes([slice[20], slice[21], slice[22], slice[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    // GIF: GIF87a / GIF89a
    if slice.len() >= 10 && (&slice[0..6] == b"GIF87a" || &slice[0..6] == b"GIF89a") {
        let w = u16::from_le_bytes([slice[6], slice[7]]) as u32;
        let h = u16::from_le_bytes([slice[8], slice[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    // WebP: RIFF....WEBP
    if slice.len() >= 30 && &slice[0..4] == b"RIFF" && &slice[8..12] == b"WEBP" {
        if let Some(dim) = parse_webp_dimensions(slice) {
            return Some(dim);
        }
    }

    // BMP: BM
    if slice.len() >= 26 && &slice[0..2] == b"BM" {
        let dib_size = u32::from_le_bytes([slice[14], slice[15], slice[16], slice[17]]);
        if dib_size >= 40 {
            let w = i32::from_le_bytes([slice[18], slice[19], slice[20], slice[21]]).unsigned_abs();
            let h = i32::from_le_bytes([slice[22], slice[23], slice[24], slice[25]]).unsigned_abs();
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }

    // JPEG: FF D8
    if slice[0] == 0xFF && slice[1] == 0xD8 {
        if let Some((w, h)) = parse_jpeg_dimensions_with_exif(slice) {
            return Some((w, h));
        }
    }

    // 兜底：TIFF / ICO / WMF / EMF / 超大 EXIF 头的 JPEG
    probe_via_wic(path)
}

/// 解析 JPEG 字节流中的 EXIF Orientation（1..=8，默认 1）。
pub fn parse_jpeg_exif_orientation(buf: &[u8]) -> u16 {
    if buf.len() < 12 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return 1;
    }
    let len = buf.len();
    let mut pos = 2usize;
    while pos + 4 < len {
        if buf[pos] != 0xFF {
            break;
        }
        while pos < len && buf[pos] == 0xFF {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        let marker = buf[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if pos + 2 > len {
            break;
        }
        let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > len {
            break;
        }
        if marker == 0xE1
            && seg_len >= 16
            && &buf[pos + 2..pos + 8] == b"Exif\0\0"
        {
            return parse_tiff_orientation(&buf[pos + 8..pos + seg_len]);
        }
        pos += seg_len;
    }
    1
}

fn parse_tiff_orientation(tiff: &[u8]) -> u16 {
    if tiff.len() < 8 {
        return 1;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return 1,
    };
    let read_u16 = |o: usize| -> u16 {
        if little_endian {
            u16::from_le_bytes([tiff[o], tiff[o + 1]])
        } else {
            u16::from_be_bytes([tiff[o], tiff[o + 1]])
        }
    };
    let read_u32 = |o: usize| -> u32 {
        if little_endian {
            u32::from_le_bytes([tiff[o], tiff[o + 1], tiff[o + 2], tiff[o + 3]])
        } else {
            u32::from_be_bytes([tiff[o], tiff[o + 1], tiff[o + 2], tiff[o + 3]])
        }
    };

    let ifd = read_u32(4) as usize;
    if ifd + 2 > tiff.len() {
        return 1;
    }
    let entries = read_u16(ifd) as usize;
    for i in 0..entries {
        let e = ifd + 2 + i * 12;
        if e + 12 > tiff.len() {
            break;
        }
        if read_u16(e) == 0x0112 {
            let val = read_u16(e + 8);
            return if (1..=8).contains(&val) { val } else { 1 };
        }
    }
    1
}

fn parse_jpeg_dimensions_with_exif(buf: &[u8]) -> Option<(u32, u32)> {
    let len = buf.len();
    let mut pos = 2usize;
    let mut orientation: u16 = 1;
    let mut dims: Option<(u32, u32)> = None;

    while pos + 4 < len {
        if buf[pos] != 0xFF {
            break;
        }
        while pos < len && buf[pos] == 0xFF {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        let marker = buf[pos];
        pos += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > len {
            break;
        }
        let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > len {
            break;
        }

        if marker == 0xE1 && seg_len >= 16 && &buf[pos + 2..pos + 8] == b"Exif\0\0" {
            orientation = parse_tiff_orientation(&buf[pos + 8..pos + seg_len]);
        } else if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) && seg_len >= 7
        {
            let h = u16::from_be_bytes([buf[pos + 3], buf[pos + 4]]) as u32;
            let w = u16::from_be_bytes([buf[pos + 5], buf[pos + 6]]) as u32;
            if w > 0 && h > 0 {
                dims = Some((w, h));
                break;
            }
        }
        pos += seg_len;
    }

    let (w, h) = dims?;
    if matches!(orientation, 5 | 6 | 7 | 8) {
        Some((h, w))
    } else {
        Some((w, h))
    }
}

fn parse_webp_dimensions(buf: &[u8]) -> Option<(u32, u32)> {
    let chunk = &buf[12..16];
    match chunk {
        b"VP8X" if buf.len() >= 30 => {
            let w = 1 + (buf[24] as u32 | ((buf[25] as u32) << 8) | ((buf[26] as u32) << 16));
            let h = 1 + (buf[27] as u32 | ((buf[28] as u32) << 8) | ((buf[29] as u32) << 16));
            Some((w, h))
        }
        b"VP8 " if buf.len() >= 30 => {
            if buf[23] == 0x9D && buf[24] == 0x01 && buf[25] == 0x2A {
                let w = (u16::from_le_bytes([buf[26], buf[27]]) & 0x3FFF) as u32;
                let h = (u16::from_le_bytes([buf[28], buf[29]]) & 0x3FFF) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            None
        }
        b"VP8L" if buf.len() >= 25 => {
            if buf[20] == 0x2F {
                let b0 = buf[21] as u32;
                let b1 = buf[22] as u32;
                let b2 = buf[23] as u32;
                let b3 = buf[24] as u32;
                let w = 1 + (b0 | ((b1 & 0x3F) << 8));
                let h = 1 + (((b1 & 0xC0) >> 6) | (b2 << 2) | ((b3 & 0x0F) << 10));
                return Some((w, h));
            }
            None
        }
        _ => None,
    }
}

fn probe_via_wic(path: &Path) -> Option<(u32, u32)> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide = os_to_wide(path.as_os_str());
        let decoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let mut w = 0u32;
        let mut h = 0u32;
        frame.GetSize(&mut w, &mut h).ok()?;
        if w > 0 && h > 0 {
            Some((w, h))
        } else {
            None
        }
    }
}
