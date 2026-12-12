use std::cell::RefCell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, IWICImagingFactory, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::win32_helpers::os_to_wide;

thread_local! {
    static TL_WIC_FACTORY: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
}

/// 获取当前线程复用的 `IWICImagingFactory`（避免每次 WIC 调用都重复 CoCreateInstance）。
pub fn with_thread_wic_factory<T>(f: impl FnOnce(&IWICImagingFactory) -> Option<T>) -> Option<T> {
    TL_WIC_FACTORY.with(|cell| {
        if cell.borrow().is_none() {
            let factory: IWICImagingFactory = unsafe {
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?
            };
            *cell.borrow_mut() = Some(factory);
        }
        let guard = cell.borrow();
        f(guard.as_ref()?)
    })
}

/// 在工作线程调用 `CoUninitialize()` 之前释放线程局部 WIC COM 对象，防止卸载后悬垂释放。
pub fn clear_thread_wic_factory() {
    TL_WIC_FACTORY.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

/// 读取文件前最多 `buf.len()` 字节（循环处理网络共享/管道的短读）。
fn read_prefix(file: &mut File, buf: &mut [u8]) -> usize {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => break,
        }
    }
    total
}

/// 超轻量级图片尺寸探测：先仅读 4KB 解析 PNG/GIF/WebP/BMP 与常规 JPEG；
/// 遇到超大元数据（>4KB，如 Photoshop XMP/ICC）的 JPEG 时通过 `seek` 精准跳过段；
/// TIFF/ICO/WMF/EMF 回退 WIC 并校正 EXIF 方向。
pub fn probe_image_size(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 4096];
    let n = read_prefix(&mut file, &mut buf);
    if n < 10 {
        return probe_via_wic(path, 1);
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

    // WebP: RIFF....WEBP（VP8L 最短 25 字节）
    if slice.len() >= 25 && &slice[0..4] == b"RIFF" && &slice[8..12] == b"WEBP" {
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

    // JPEG: FF D8（先在 4KB 缓冲中快扫，未命中 SOF 再流式 seek 跳过大 EXIF/ICC/XMP 段）
    if slice[0] == 0xFF && slice[1] == 0xD8 {
        if let Some(dim) = parse_jpeg_dimensions_with_exif(slice) {
            return Some(dim);
        }
        if let Some(dim) = probe_jpeg_streaming(&mut file) {
            return Some(dim);
        }
        let ori = parse_jpeg_exif_orientation(slice);
        return probe_via_wic(path, ori);
    }

    // TIFF: II*\0 or MM\0* -> 读取 EXIF 方向后再由 WIC 获取尺寸
    let tiff_ori = if slice.len() >= 8
        && ((&slice[0..4] == b"II\x2A\x00") || (&slice[0..4] == b"MM\x00\x2A"))
    {
        parse_tiff_orientation(slice)
    } else {
        1
    };

    probe_via_wic(path, tiff_ori)
}

/// 从任意 JPEG/TIFF 字节头或文件路径提取 EXIF 方向（1..=8，默认 1）。
pub fn probe_file_exif_orientation(path: &Path) -> u16 {
    let Ok(mut file) = File::open(path) else {
        return 1;
    };
    let mut buf = [0u8; 65536];
    let n = read_prefix(&mut file, &mut buf);
    if n < 8 {
        return 1;
    }
    let slice = &buf[..n];
    if slice[0] == 0xFF && slice[1] == 0xD8 {
        parse_jpeg_exif_orientation(slice)
    } else if (&slice[0..4] == b"II\x2A\x00") || (&slice[0..4] == b"MM\x00\x2A") {
        parse_tiff_orientation(slice)
    } else {
        1
    }
}

/// 解析 JPEG 字节流中的 EXIF Orientation（1..=8，默认 1）。
pub fn parse_jpeg_exif_orientation(buf: &[u8]) -> u16 {
    if buf.len() < 12 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return 1;
    }
    let len = buf.len();
    let mut pos = 2usize;
    while pos + 2 <= len {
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
        // 跳过无长度字段的独立标记（RST0..RST7, TEM）
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > len {
            break;
        }
        let seg_len = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        let Some(seg_end) = pos.checked_add(seg_len) else {
            break;
        };
        if seg_len < 2 || seg_end > len {
            break;
        }
        if marker == 0xE1 && seg_len >= 16 && &buf[pos + 2..pos + 8] == b"Exif\0\0" {
            return parse_tiff_orientation(&buf[pos + 8..seg_end]);
        }
        pos = seg_end;
    }
    1
}

/// 安全解析 TIFF IFD0 中的 Orientation 标签（0x0112），全路径防整数溢出。
pub fn parse_tiff_orientation(tiff: &[u8]) -> u16 {
    if tiff.len() < 8 {
        return 1;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return 1,
    };
    let read_u16 = |o: usize| -> Option<u16> {
        let end = o.checked_add(2)?;
        if end > tiff.len() {
            return None;
        }
        Some(if little_endian {
            u16::from_le_bytes([tiff[o], tiff[o + 1]])
        } else {
            u16::from_be_bytes([tiff[o], tiff[o + 1]])
        })
    };
    let read_u32 = |o: usize| -> Option<u32> {
        let end = o.checked_add(4)?;
        if end > tiff.len() {
            return None;
        }
        Some(if little_endian {
            u32::from_le_bytes([tiff[o], tiff[o + 1], tiff[o + 2], tiff[o + 3]])
        } else {
            u32::from_be_bytes([tiff[o], tiff[o + 1], tiff[o + 2], tiff[o + 3]])
        })
    };

    let Some(ifd_u32) = read_u32(4) else {
        return 1;
    };
    let ifd = ifd_u32 as usize;
    let Some(entries) = read_u16(ifd) else {
        return 1;
    };
    let entries = (entries as usize).min(256);
    let Some(base) = ifd.checked_add(2) else {
        return 1;
    };

    for i in 0..entries {
        let Some(off) = i.checked_mul(12).and_then(|d| base.checked_add(d)) else {
            break;
        };
        if off.checked_add(12).map(|e| e > tiff.len()).unwrap_or(true) {
            break;
        }
        if read_u16(off) == Some(0x0112) {
            if let Some(val) = read_u16(off + 8) {
                return if (1..=8).contains(&val) { val } else { 1 };
            }
        }
    }
    1
}

fn is_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
    )
}

fn parse_jpeg_dimensions_with_exif(buf: &[u8]) -> Option<(u32, u32)> {
    let len = buf.len();
    let mut pos = 2usize;
    let mut orientation: u16 = 1;
    let mut dims: Option<(u32, u32)> = None;

    while pos + 2 <= len {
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
        let seg_end = pos.checked_add(seg_len)?;
        if seg_len < 2 || seg_end > len {
            break;
        }

        if marker == 0xE1 && seg_len >= 16 && &buf[pos + 2..pos + 8] == b"Exif\0\0" {
            orientation = parse_tiff_orientation(&buf[pos + 8..seg_end]);
        } else if is_sof_marker(marker) && seg_len >= 7 {
            let h = u16::from_be_bytes([buf[pos + 3], buf[pos + 4]]) as u32;
            let w = u16::from_be_bytes([buf[pos + 5], buf[pos + 6]]) as u32;
            if w > 0 && h > 0 {
                dims = Some((w, h));
                break;
            }
        }
        pos = seg_end;
    }

    let (w, h) = dims?;
    if matches!(orientation, 5 | 6 | 7 | 8) {
        Some((h, w))
    } else {
        Some((w, h))
    }
}

/// 流式跳转扫描含超大 EXIF/ICC/XMP 元数据的 JPEG（跳过大段不读入全文件）。
fn probe_jpeg_streaming(file: &mut File) -> Option<(u32, u32)> {
    file.seek(SeekFrom::Start(2)).ok()?;
    let mut orientation: u16 = 1;
    let mut b = [0u8; 1];

    for _ in 0..512 {
        file.read_exact(&mut b).ok()?;
        if b[0] != 0xFF {
            return None;
        }
        let mut marker = 0xFF;
        while marker == 0xFF {
            file.read_exact(&mut b).ok()?;
            marker = b[0];
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        let mut len_buf = [0u8; 2];
        file.read_exact(&mut len_buf).ok()?;
        let seg_len = u16::from_be_bytes(len_buf) as usize;
        if seg_len < 2 {
            return None;
        }
        let payload_len = seg_len - 2;

        if marker == 0xE1 && payload_len >= 14 {
            let read_len = payload_len.min(65536);
            let mut app1 = vec![0u8; read_len];
            file.read_exact(&mut app1).ok()?;
            if &app1[0..6] == b"Exif\0\0" {
                orientation = parse_tiff_orientation(&app1[6..]);
            }
            if payload_len > read_len {
                file.seek(SeekFrom::Current((payload_len - read_len) as i64))
                    .ok()?;
            }
        } else if is_sof_marker(marker) && payload_len >= 5 {
            let mut sof = [0u8; 5];
            file.read_exact(&mut sof).ok()?;
            let h = u16::from_be_bytes([sof[1], sof[2]]) as u32;
            let w = u16::from_be_bytes([sof[3], sof[4]]) as u32;
            if w > 0 && h > 0 {
                return Some(if matches!(orientation, 5 | 6 | 7 | 8) {
                    (h, w)
                } else {
                    (w, h)
                });
            }
            return None;
        } else {
            file.seek(SeekFrom::Current(payload_len as i64)).ok()?;
        }
    }
    None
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

fn probe_via_wic(path: &Path, exif_orientation: u16) -> Option<(u32, u32)> {
    with_thread_wic_factory(|factory| unsafe {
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
            Some(if matches!(exif_orientation, 5 | 6 | 7 | 8) {
                (h, w)
            } else {
                (w, h)
            })
        } else {
            None
        }
    })
}
