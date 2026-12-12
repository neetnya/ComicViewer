use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gif::{DisposalMethod, Repeat};

use crate::decoder::DecodedImage;

/// 单个 GIF 画布最大允许像素字节数（128 MiB），防止畸形逻辑屏头 OOM。
const MAX_GIF_CANVAS_BYTES: usize = 128 * 1024 * 1024;

/// 流式 GIF 播放器：
/// - 压缩源字节以 `Arc<[u8]>` 共享（零拷贝循环重置，省去双倍压缩内存）；
/// - 直接在 `current_frame.premul_bgra` 上增量合成 BGRA32（仅对局部脏矩形做 R↔B，消除每帧整画布分配）；
/// - 递增 `frame_gen` 供 GPU 渲染器仅在换帧时复用更新显存纹理；
/// - 严格防护越界帧、截断尾帧与有限循环次数，并避免累积帧延迟漂移。
pub struct StreamingGif {
    #[allow(dead_code)]
    pub path: PathBuf,
    raw_bytes: Option<Arc<[u8]>>,
    decoder: Option<gif::Decoder<Cursor<Arc<[u8]>>>>,
    pub canvas_w: u32,
    pub canvas_h: u32,
    prev_snapshot: Option<Vec<u8>>,
    pending_disposal: PendingDisposal,
    pub current_frame: DecodedImage,
    pub frame_gen: u64,
    pub next_frame_due: Instant,
    pub is_animated: bool,
    repeat_mode: Repeat,
    loops_completed: u16,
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
    /// 打开 GIF 并仅解码第一帧（可在后台工作线程执行，避免阻塞 UI 线程）。
    pub fn open(path: &Path) -> Option<Self> {
        let bytes: Arc<[u8]> = Arc::from(fs::read(path).ok()?);
        let decoder = create_gif_decoder(Arc::clone(&bytes))?;
        let cw = decoder.width() as u32;
        let ch = decoder.height() as u32;
        let canvas_bytes = (cw as usize).checked_mul(ch as usize)?.checked_mul(4)?;
        if canvas_bytes == 0 || canvas_bytes > MAX_GIF_CANVAS_BYTES {
            return None;
        }
        let repeat_mode = decoder.repeat();

        let mut canvas_bgra = Vec::new();
        canvas_bgra.try_reserve_exact(canvas_bytes).ok()?;
        canvas_bgra.resize(canvas_bytes, 0);

        let now = Instant::now();
        let mut player = Self {
            path: path.to_path_buf(),
            raw_bytes: Some(bytes),
            decoder: Some(decoder),
            canvas_w: cw,
            canvas_h: ch,
            prev_snapshot: None,
            pending_disposal: PendingDisposal::default(),
            current_frame: DecodedImage {
                width: cw,
                height: ch,
                orig_width: cw,
                orig_height: ch,
                premul_bgra: canvas_bgra,
            },
            frame_gen: 0,
            next_frame_due: now,
            is_animated: true,
            repeat_mode,
            loops_completed: 0,
            frame_counter: 0,
        };

        if !player.advance_frame_internal(now) {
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

    fn stop_animation(&mut self) {
        self.is_animated = false;
        self.decoder = None;
        self.raw_bytes = None;
        self.prev_snapshot = None;
    }

    fn advance_frame_internal(&mut self, now: Instant) -> bool {
        let Some(ref mut decoder) = self.decoder else {
            self.is_animated = false;
            return false;
        };

        // 先尝试读下一帧，读取成功后再执行上一帧的 Disposal（避免遇错/EOF 时误清画布）
        let read_res = decoder.read_next_frame();
        match read_res {
            Ok(Some(frame)) => {
                apply_pending_disposal(
                    self.canvas_w,
                    self.canvas_h,
                    &mut self.current_frame.premul_bgra,
                    &self.prev_snapshot,
                    &mut self.pending_disposal,
                );
                compose_frame_into_bgra(
                    self.canvas_w,
                    self.canvas_h,
                    &mut self.current_frame.premul_bgra,
                    &mut self.prev_snapshot,
                    &mut self.pending_disposal,
                    &mut self.next_frame_due,
                    frame,
                    now,
                    self.frame_counter == 0,
                );
                self.frame_counter += 1;
                self.frame_gen = self.frame_gen.wrapping_add(1);
                return true;
            }
            Ok(None) | Err(_) => {
                // 单帧静态 GIF 或首帧即失败：释放解码器与压缩源字节
                if self.frame_counter <= 1 {
                    self.stop_animation();
                    return false;
                }
            }
        }

        // 检查有限重复次数（GIF NETSCAPE2.0 规范：Finite(n) 表示循环重播 n 次，共播放 n + 1 轮）
        if let Repeat::Finite(max_repeats) = self.repeat_mode {
            if self.loops_completed >= max_repeats {
                self.stop_animation();
                return false;
            }
            self.loops_completed = self.loops_completed.saturating_add(1);
        }

        // 循环回到第 0 帧（Arc<[u8]> 零拷贝重置）
        let Some(bytes) = self.raw_bytes.as_ref().map(Arc::clone) else {
            self.stop_animation();
            return false;
        };
        let Some(mut new_dec) = create_gif_decoder(bytes) else {
            self.stop_animation();
            return false;
        };

        self.current_frame.premul_bgra.fill(0);
        self.prev_snapshot = None;
        self.pending_disposal = PendingDisposal::default();
        self.frame_counter = 0;

        if let Ok(Some(frame)) = new_dec.read_next_frame() {
            compose_frame_into_bgra(
                self.canvas_w,
                self.canvas_h,
                &mut self.current_frame.premul_bgra,
                &mut self.prev_snapshot,
                &mut self.pending_disposal,
                &mut self.next_frame_due,
                frame,
                now,
                false,
            );
            self.decoder = Some(new_dec);
            self.frame_counter = 1;
            self.frame_gen = self.frame_gen.wrapping_add(1);
            true
        } else {
            self.stop_animation();
            false
        }
    }
}

fn apply_pending_disposal(
    canvas_w: u32,
    canvas_h: u32,
    canvas_bgra: &mut [u8],
    prev_snapshot: &Option<Vec<u8>>,
    pending_disposal: &mut PendingDisposal,
) {
    let p = *pending_disposal;
    *pending_disposal = PendingDisposal::default();

    match p.method {
        DisposalMethod::Background => {
            let cw = canvas_w as usize;
            let ch = canvas_h as usize;
            // 防护：left >= cw 或 top >= ch 时立刻返回，避免切片越界 Panic
            if p.left >= cw || p.top >= ch {
                return;
            }
            let draw_w = p.width.min(cw - p.left);
            let draw_h = p.height.min(ch - p.top);
            if draw_w == 0 || draw_h == 0 {
                return;
            }
            for y in 0..draw_h {
                let row = ((p.top + y) * cw + p.left) * 4;
                let end = row + draw_w * 4;
                if end <= canvas_bgra.len() {
                    canvas_bgra[row..end].fill(0);
                }
            }
        }
        DisposalMethod::Previous => {
            if let Some(ref snap) = prev_snapshot {
                if snap.len() == canvas_bgra.len() {
                    canvas_bgra.copy_from_slice(snap);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn compose_frame_into_bgra(
    canvas_w: u32,
    canvas_h: u32,
    canvas_bgra: &mut [u8],
    prev_snapshot: &mut Option<Vec<u8>>,
    pending_disposal: &mut PendingDisposal,
    next_frame_due: &mut Instant,
    frame: &gif::Frame<'_>,
    now: Instant,
    is_first_frame: bool,
) {
    let cw = canvas_w as usize;
    let ch = canvas_h as usize;
    let left = frame.left as usize;
    let top = frame.top as usize;
    let fw = frame.width as usize;
    let fh = frame.height as usize;

    if frame.dispose == DisposalMethod::Previous {
        let snap = prev_snapshot.get_or_insert_with(|| vec![0u8; canvas_bgra.len()]);
        if snap.len() != canvas_bgra.len() {
            snap.resize(canvas_bgra.len(), 0);
        }
        snap.copy_from_slice(canvas_bgra);
    }

    if left < cw && top < ch {
        let draw_w = fw.min(cw - left);
        let draw_h = fh.min(ch - top);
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
                if di + 3 >= canvas_bgra.len() {
                    break;
                }
                // GIF 帧仅含完全透明 (0) 或完全不透明 (255)，直接原地写入 BGRA32
                canvas_bgra[di] = src[si + 2];
                canvas_bgra[di + 1] = src[si + 1];
                canvas_bgra[di + 2] = src[si];
                canvas_bgra[di + 3] = 255;
            }
        }
    }

    *pending_disposal = PendingDisposal {
        method: frame.dispose,
        left,
        top,
        width: fw,
        height: fh,
    };

    // delay <= 1（<= 10ms）回退到 100ms
    let delay = Duration::from_millis(if frame.delay <= 1 {
        100u64
    } else {
        (frame.delay as u64) * 10
    });

    // 基于上一帧计划截止时间递增，避免 15.6ms 定时器粒度导致累积降速漂移
    if is_first_frame {
        *next_frame_due = now + delay;
    } else {
        let candidate = *next_frame_due + delay;
        *next_frame_due = if candidate < now {
            now + delay
        } else {
            candidate
        };
    }
}

fn create_gif_decoder(bytes: Arc<[u8]>) -> Option<gif::Decoder<Cursor<Arc<[u8]>>>> {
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
        assert_eq!(player.frame_gen, 1);
        // 第 1 帧为纯红 -> BGRA = (0, 0, 255, 255)
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 0, 255, 255]);

        // 推进到第 2 帧 -> 纯绿 BGRA = (0, 255, 0, 255)
        let t2 = player.next_frame_due + Duration::from_millis(1);
        assert!(player.tick(t2));
        assert_eq!(player.frame_gen, 2);
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 255, 0, 255]);

        // 再次推进 -> 循环回第 1 帧纯红
        let t3 = player.next_frame_due + Duration::from_millis(1);
        assert!(player.tick(t3));
        assert_eq!(player.frame_gen, 3);
        assert_eq!(&player.current_frame.premul_bgra[0..4], &[0, 0, 255, 255]);

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn disposal_background_out_of_bounds_left_does_not_panic() {
        let mut canvas = vec![255u8; 10 * 10 * 4];
        let mut pending = PendingDisposal {
            method: DisposalMethod::Background,
            left: 20, // 超出画布宽 10
            top: 9,
            width: 5,
            height: 1,
        };
        apply_pending_disposal(10, 10, &mut canvas, &None, &mut pending);
        assert_eq!(canvas[0], 255);
    }
}
