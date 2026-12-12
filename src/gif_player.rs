use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gif::DisposalMethod;

use crate::decoder::{rgba_to_premul_bgra, DecodedImage};

/// 流式 GIF 播放器：仅常驻压缩源字节 + 单份画布缓冲区，按时间轴逐帧增量解码与合成。
/// 相比一次性把 200 帧全部解码进内存的方案，大图 GIF 内存峰值降低 1~2 个数量级。
pub struct StreamingGif {
    #[allow(dead_code)]
    pub path: PathBuf,
    raw_bytes: Vec<u8>,
    decoder: gif::Decoder<Cursor<Vec<u8>>>,
    pub canvas_w: u32,
    pub canvas_h: u32,
    canvas_rgba: Vec<u8>,
    prev_snapshot: Option<Vec<u8>>,
    pending_disposal: PendingDisposal,
    pub current_frame: DecodedImage,
    pub next_frame_due: Instant,
    pub is_animated: bool,
    frame_counter: usize,
}

#[derive(Clone, Copy)]
struct PendingDisposal {
    method: DisposalMethod,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

impl Default for PendingDisposal {
    fn default() -> Self {
        Self {
            method: DisposalMethod::Any,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
        }
    }
}

impl StreamingGif {
    /// 打开 GIF 并仅解码第一帧（毫秒级首帧呈现）。
    pub fn open(path: &Path) -> Option<Self> {
        let raw_bytes = fs::read(path).ok()?;
        let decoder = create_gif_decoder(raw_bytes.clone())?;
        let cw = decoder.width() as u32;
        let ch = decoder.height() as u32;
        if cw == 0 || ch == 0 {
            return None;
        }

        let mut player = Self {
            path: path.to_path_buf(),
            raw_bytes,
            decoder,
            canvas_w: cw,
            canvas_h: ch,
            canvas_rgba: vec![0u8; (cw as usize) * (ch as usize) * 4],
            prev_snapshot: None,
            pending_disposal: PendingDisposal::default(),
            current_frame: DecodedImage {
                width: cw,
                height: ch,
                orig_width: cw,
                orig_height: ch,
                premul_bgra: vec![0u8; (cw as usize) * (ch as usize) * 4],
            },
            next_frame_due: Instant::now(),
            is_animated: true,
            frame_counter: 0,
        };

        if !player.advance_frame_internal(Instant::now()) {
            return None;
        }
        Some(player)
    }

    /// 若已到达下一帧时间，推进并合成下一帧；返回 `true` 表示画面已更新需要重绘。
    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.is_animated || now < self.next_frame_due {
            return false;
        }
        self.advance_frame_internal(now)
    }

    fn advance_frame_internal(&mut self, now: Instant) -> bool {
        self.apply_pending_disposal();

        let got_frame = match self.decoder.read_next_frame() {
            Ok(Some(frame)) => {
                compose_frame_into(
                    self.canvas_w,
                    self.canvas_h,
                    &mut self.canvas_rgba,
                    &mut self.prev_snapshot,
                    &mut self.current_frame,
                    &mut self.pending_disposal,
                    &mut self.next_frame_due,
                    frame,
                    now,
                );
                true
            }
            Ok(None) => false,
            Err(_) => return false,
        };

        if got_frame {
            self.frame_counter += 1;
            return true;
        }

        // 到达文件尾：如果整张 GIF 只有 1 帧，标记为静态图停止定时器
        if self.frame_counter <= 1 {
            self.is_animated = false;
            return false;
        }

        // 循环播放：重置解码器与画布，回到第 0 帧
        let Some(new_dec) = create_gif_decoder(self.raw_bytes.clone()) else {
            self.is_animated = false;
            return false;
        };
        self.decoder = new_dec;
        self.canvas_rgba.fill(0);
        self.prev_snapshot = None;
        self.pending_disposal = PendingDisposal::default();
        self.frame_counter = 0;

        if let Ok(Some(frame)) = self.decoder.read_next_frame() {
            compose_frame_into(
                self.canvas_w,
                self.canvas_h,
                &mut self.canvas_rgba,
                &mut self.prev_snapshot,
                &mut self.current_frame,
                &mut self.pending_disposal,
                &mut self.next_frame_due,
                frame,
                now,
            );
            self.frame_counter = 1;
            return true;
        }
        false
    }

    fn apply_pending_disposal(&mut self) {
        let p = self.pending_disposal;
        match p.method {
            DisposalMethod::Background => {
                let cw = self.canvas_w as usize;
                let ch = self.canvas_h as usize;
                let draw_w = p.width.min(cw.saturating_sub(p.left));
                let draw_h = p.height.min(ch.saturating_sub(p.top));
                for y in 0..draw_h {
                    let row = ((p.top + y) * cw + p.left) * 4;
                    self.canvas_rgba[row..row + draw_w * 4].fill(0);
                }
            }
            DisposalMethod::Previous => {
                if let Some(ref snap) = self.prev_snapshot {
                    if snap.len() == self.canvas_rgba.len() {
                        self.canvas_rgba.copy_from_slice(snap);
                    }
                }
            }
            _ => {}
        }
        self.pending_disposal = PendingDisposal::default();
    }
}

#[allow(clippy::too_many_arguments)]
fn compose_frame_into(
    canvas_w: u32,
    canvas_h: u32,
    canvas_rgba: &mut Vec<u8>,
    prev_snapshot: &mut Option<Vec<u8>>,
    current_frame: &mut DecodedImage,
    pending_disposal: &mut PendingDisposal,
    next_frame_due: &mut Instant,
    frame: &gif::Frame<'_>,
    now: Instant,
) {
    let cw = canvas_w as usize;
    let ch = canvas_h as usize;
    let left = frame.left as usize;
    let top = frame.top as usize;
    let fw = frame.width as usize;
    let fh = frame.height as usize;

    if frame.dispose == DisposalMethod::Previous {
        let snap = prev_snapshot.get_or_insert_with(|| vec![0u8; canvas_rgba.len()]);
        if snap.len() != canvas_rgba.len() {
            snap.resize(canvas_rgba.len(), 0);
        }
        snap.copy_from_slice(canvas_rgba);
    }

    let draw_w = fw.min(cw.saturating_sub(left));
    let draw_h = fh.min(ch.saturating_sub(top));
    let src = frame.buffer.as_ref();

    for y in 0..draw_h {
        let src_row = y * fw * 4;
        let dst_row = ((top + y) * cw + left) * 4;
        for x in 0..draw_w {
            let si = src_row + x * 4;
            if si + 3 >= src.len() {
                break;
            }
            let a = src[si + 3];
            if a == 0 {
                continue;
            }
            let di = dst_row + x * 4;
            if a == 255 {
                canvas_rgba[di..di + 4].copy_from_slice(&src[si..si + 4]);
            } else {
                let inv = 255u32 - a as u32;
                let af = a as u32;
                canvas_rgba[di] =
                    ((src[si] as u32 * af + canvas_rgba[di] as u32 * inv) / 255) as u8;
                canvas_rgba[di + 1] =
                    ((src[si + 1] as u32 * af + canvas_rgba[di + 1] as u32 * inv) / 255) as u8;
                canvas_rgba[di + 2] =
                    ((src[si + 2] as u32 * af + canvas_rgba[di + 2] as u32 * inv) / 255) as u8;
                canvas_rgba[di + 3] =
                    (af + (canvas_rgba[di + 3] as u32 * inv) / 255).min(255) as u8;
            }
        }
    }

    *current_frame = DecodedImage {
        width: canvas_w,
        height: canvas_h,
        orig_width: canvas_w,
        orig_height: canvas_h,
        premul_bgra: rgba_to_premul_bgra(canvas_rgba),
    };

    *pending_disposal = PendingDisposal {
        method: frame.dispose,
        left,
        top,
        width: fw,
        height: fh,
    };

    // 与 WPF 版一致：delay <= 1（<= 10ms）回退到 100ms
    let delay_ms = if frame.delay <= 1 {
        100u64
    } else {
        (frame.delay as u64) * 10
    };
    *next_frame_due = now + Duration::from_millis(delay_ms);
}

fn create_gif_decoder(bytes: Vec<u8>) -> Option<gif::Decoder<Cursor<Vec<u8>>>> {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::RGBA);
    opts.read_info(Cursor::new(bytes)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_gif_decodes_and_loops_two_frames() {
        let tmp = std::env::temp_dir().join("comic_viewer_rust_test_anim.gif");
        {
            let mut file = fs::File::create(&tmp).expect("create temp gif");
            let palette = [255, 0, 0, 0, 255, 0]; // color 0 = red, color 1 = green
            let mut enc = gif::Encoder::new(&mut file, 4, 4, &palette).expect("gif encoder");
            enc.set_repeat(gif::Repeat::Infinite).expect("repeat");

            let mut f1 = gif::Frame::default();
            f1.width = 4;
            f1.height = 4;
            f1.delay = 5; // 50ms
            f1.buffer = std::borrow::Cow::Owned(vec![0u8; 16]);
            enc.write_frame(&f1).expect("frame 1");

            let mut f2 = gif::Frame::default();
            f2.width = 4;
            f2.height = 4;
            f2.delay = 5;
            f2.buffer = std::borrow::Cow::Owned(vec![1u8; 16]);
            enc.write_frame(&f2).expect("frame 2");
        }

        let mut player = StreamingGif::open(&tmp).expect("open streaming gif");
        assert_eq!((player.canvas_w, player.canvas_h), (4, 4));
        // 第 1 帧为纯红 -> BGRA = (0, 0, 255, 255)
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 0, 255, 255]);

        // 推进到第 2 帧 -> 纯绿 BGRA = (0, 255, 0, 255)
        let t2 = player.next_frame_due + Duration::from_millis(1);
        assert!(player.tick(t2));
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 255, 0, 255]);

        // 再次推进 -> 循环回第 1 帧纯红
        let t3 = player.next_frame_due + Duration::from_millis(1);
        assert!(player.tick(t3));
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 0, 255, 255]);

        let _ = fs::remove_file(&tmp);
    }
}
