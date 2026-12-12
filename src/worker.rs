use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::decoder::{decode_image, DecodedImage};
use crate::gif_player::StreamingGif;
use crate::header_probe::{clear_thread_wic_factory, probe_image_size};
use crate::navigation;

/// 后台任务完成后向主窗口投递的自定义消息（合并唤醒，防止消息队列溢出）。
pub const WM_APP_WORKER_READY: u32 = WM_APP + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Low = 0,
    Normal = 1,
    High = 2,
}

pub enum WorkerJob {
    DecodeImage {
        epoch: u64,
        page_index: usize,
        path: PathBuf,
        max_width: u32,
        for_image_mode: bool,
    },
    OpenGif {
        epoch: u64,
        page_index: usize,
        path: PathBuf,
        for_image_mode: bool,
    },
    MeasureHeader {
        epoch: u64,
        page_index: usize,
        path: PathBuf,
    },
    ListSidebar {
        sidebar_epoch: u64,
        folder: Option<PathBuf>,
    },
    CountSidebarBatch {
        sidebar_epoch: u64,
        start_index: usize,
        folders: Vec<PathBuf>,
    },
    ListFolderImages {
        epoch: u64,
        probe_epoch: Option<u64>,
        folder: PathBuf,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
    },
    FindSiblingFolder {
        epoch: u64,
        current_folder: PathBuf,
        next: bool,
    },
    CopyFullImage {
        copy_seq: u64,
        path: PathBuf,
    },
}

impl WorkerJob {
    fn is_lifo(&self) -> bool {
        matches!(self, Self::DecodeImage { .. } | Self::OpenGif { .. })
    }

    fn is_stale(&self, cur_load: u64, cur_sidebar: u64, cur_probe: u64) -> bool {
        match self {
            Self::DecodeImage { epoch, .. }
            | Self::OpenGif { epoch, .. }
            | Self::MeasureHeader { epoch, .. }
            | Self::FindSiblingFolder { epoch, .. } => *epoch != cur_load,
            Self::ListFolderImages {
                epoch, probe_epoch, ..
            } => {
                if let Some(pe) = probe_epoch {
                    *pe != cur_probe
                } else {
                    *epoch != cur_load
                }
            }
            Self::ListSidebar { sidebar_epoch, .. }
            | Self::CountSidebarBatch { sidebar_epoch, .. } => *sidebar_epoch != cur_sidebar,
            Self::CopyFullImage { .. } => false,
        }
    }
}

pub enum WorkerResult {
    ImageDecoded {
        epoch: u64,
        page_index: usize,
        path: PathBuf,
        max_width: u32,
        for_image_mode: bool,
        image: Option<Arc<DecodedImage>>,
    },
    GifOpened {
        epoch: u64,
        page_index: usize,
        path: PathBuf,
        for_image_mode: bool,
        gif: Option<StreamingGif>,
    },
    HeaderMeasured {
        epoch: u64,
        page_index: usize,
        size: Option<(u32, u32)>,
    },
    SidebarListed {
        sidebar_epoch: u64,
        folder: Option<PathBuf>,
        dirs: Vec<PathBuf>,
    },
    SidebarCounts {
        sidebar_epoch: u64,
        start_index: usize,
        counts: Vec<usize>,
    },
    FolderImagesListed {
        epoch: u64,
        probe_epoch: Option<u64>,
        folder: PathBuf,
        images: Vec<PathBuf>,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
    },
    SiblingFolderFound {
        epoch: u64,
        next: bool,
        target: Option<PathBuf>,
    },
    FullImageForClipboard {
        copy_seq: u64,
        image: Option<DecodedImage>,
    },
}

struct QueuedJob {
    priority: Priority,
    seq: u64,
    job: WorkerJob,
}

impl PartialEq for QueuedJob {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}

impl Eq for QueuedJob {}

impl PartialOrd for QueuedJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedJob {
    fn cmp(&self, other: &Self) -> Ordering {
        // 高优先级先出；同优先级下图像解码用 LIFO（最新滚动到达的可见页优先），其余用 FIFO
        self.priority.cmp(&other.priority).then_with(|| {
            if self.job.is_lifo() && other.job.is_lifo() {
                self.seq.cmp(&other.seq)
            } else {
                other.seq.cmp(&self.seq)
            }
        })
    }
}

struct QueueState {
    heap: BinaryHeap<QueuedJob>,
    shutdown: bool,
}

struct SharedState {
    queue: Mutex<QueueState>,
    cv: Condvar,
    results: Mutex<VecDeque<WorkerResult>>,
    wakeup_posted: AtomicBool,
    load_epoch: AtomicU64,
    sidebar_epoch: AtomicU64,
    probe_epoch: AtomicU64,
    seq: AtomicU64,
    hwnd_raw: isize,
}

/// 优先级后台线程池：
/// - `shutdown` 位于队列 Mutex 内，彻底消除 Condvar 丢失唤醒死锁；
/// - 切目录时主动 `retain` 裁剪过期任务；
/// - `PostMessageW` 合并唤醒，防 10,000 消息上限；
/// - `CountSidebarBatch` 遇到高优先级任务主动礼让，不饿死翻页解码。
pub struct WorkerPool {
    shared: Arc<SharedState>,
    threads: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub fn new(hwnd: HWND) -> Self {
        let cores = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let worker_count = (cores / 2).clamp(2, 6);

        let shared = Arc::new(SharedState {
            queue: Mutex::new(QueueState {
                heap: BinaryHeap::new(),
                shutdown: false,
            }),
            cv: Condvar::new(),
            results: Mutex::new(VecDeque::new()),
            wakeup_posted: AtomicBool::new(false),
            load_epoch: AtomicU64::new(1),
            sidebar_epoch: AtomicU64::new(1),
            probe_epoch: AtomicU64::new(1),
            seq: AtomicU64::new(1),
            hwnd_raw: hwnd.0 as isize,
        });

        let mut threads = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let st = Arc::clone(&shared);
            threads.push(thread::spawn(move || worker_loop(st)));
        }

        Self { shared, threads }
    }

    pub fn set_load_epoch(&self, epoch: u64) {
        self.shared.load_epoch.store(epoch, AtomicOrdering::Release);
        self.prune_stale_jobs();
    }

    pub fn set_sidebar_epoch(&self, epoch: u64) {
        self.shared
            .sidebar_epoch
            .store(epoch, AtomicOrdering::Release);
        self.prune_stale_jobs();
    }

    pub fn set_probe_epoch(&self, epoch: u64) {
        self.shared
            .probe_epoch
            .store(epoch, AtomicOrdering::Release);
        self.prune_stale_jobs();
    }

    fn prune_stale_jobs(&self) {
        let cur_load = self.shared.load_epoch.load(AtomicOrdering::Acquire);
        let cur_sidebar = self.shared.sidebar_epoch.load(AtomicOrdering::Acquire);
        let cur_probe = self.shared.probe_epoch.load(AtomicOrdering::Acquire);
        if let Ok(mut q) = self.shared.queue.lock() {
            q.heap
                .retain(|item| !item.job.is_stale(cur_load, cur_sidebar, cur_probe));
        }
    }

    pub fn submit(&self, priority: Priority, job: WorkerJob) {
        let seq = self.shared.seq.fetch_add(1, AtomicOrdering::Relaxed);
        {
            let Ok(mut q) = self.shared.queue.lock() else {
                return;
            };
            if q.shutdown {
                return;
            }
            q.heap.push(QueuedJob { priority, seq, job });
        }
        // 释放锁后再唤醒，消除立即争锁抖动
        self.shared.cv.notify_one();
    }

    pub fn drain_results(&self) -> VecDeque<WorkerResult> {
        self.shared
            .wakeup_posted
            .store(false, AtomicOrdering::Release);
        if let Ok(mut r) = self.shared.results.lock() {
            std::mem::take(&mut *r)
        } else {
            VecDeque::new()
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            if let Ok(mut q) = self.shared.queue.lock() {
                q.shutdown = true;
                q.heap.clear();
            }
        }
        self.shared.cv.notify_all();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn push_result(shared: &SharedState, result: WorkerResult) {
    let is_shutdown = shared.queue.lock().map(|q| q.shutdown).unwrap_or(true);
    if is_shutdown {
        return;
    }
    if let Ok(mut r) = shared.results.lock() {
        r.push_back(result);
    }
    // 合并 PostMessageW 唤醒：仅当未有待消费通知时发一次，避免消息队列 10,000 配额溢出
    if !shared
        .wakeup_posted
        .swap(true, AtomicOrdering::AcqRel)
    {
        unsafe {
            let hwnd = HWND(shared.hwnd_raw as *mut std::ffi::c_void);
            let _ = PostMessageW(hwnd, WM_APP_WORKER_READY, WPARAM(0), LPARAM(0));
        }
    }
}

fn has_pending_high_job(shared: &SharedState) -> bool {
    shared
        .queue
        .lock()
        .map(|q| {
            q.shutdown
                || q.heap
                    .peek()
                    .map(|top| top.priority == Priority::High)
                    .unwrap_or(false)
        })
        .unwrap_or(true)
}

fn worker_loop(shared: Arc<SharedState>) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };

    'outer: loop {
        let job = {
            let mut q = match shared.queue.lock() {
                Ok(g) => g,
                Err(_) => break 'outer,
            };
            while q.heap.is_empty() && !q.shutdown {
                q = match shared.cv.wait(q) {
                    Ok(g) => g,
                    Err(_) => break 'outer,
                };
            }
            if q.shutdown {
                break 'outer;
            }
            q.heap.pop()
        };

        let Some(QueuedJob { job, .. }) = job else {
            continue;
        };

        let cur_load = shared.load_epoch.load(AtomicOrdering::Acquire);
        let cur_sidebar = shared.sidebar_epoch.load(AtomicOrdering::Acquire);
        let cur_probe = shared.probe_epoch.load(AtomicOrdering::Acquire);
        if job.is_stale(cur_load, cur_sidebar, cur_probe) {
            continue;
        }

        let result = match job {
            WorkerJob::DecodeImage {
                epoch,
                page_index,
                path,
                max_width,
                for_image_mode,
            } => {
                let image = decode_image(&path, max_width).map(Arc::new);
                if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::ImageDecoded {
                    epoch,
                    page_index,
                    path,
                    max_width,
                    for_image_mode,
                    image,
                }
            }
            WorkerJob::OpenGif {
                epoch,
                page_index,
                path,
                for_image_mode,
            } => {
                let gif = StreamingGif::open(&path);
                if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::GifOpened {
                    epoch,
                    page_index,
                    path,
                    for_image_mode,
                    gif,
                }
            }
            WorkerJob::MeasureHeader {
                epoch,
                page_index,
                path,
            } => {
                let size = probe_image_size(&path);
                if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::HeaderMeasured {
                    epoch,
                    page_index,
                    size,
                }
            }
            WorkerJob::ListSidebar {
                sidebar_epoch,
                folder,
            } => {
                let dirs = match folder.as_deref() {
                    Some(f) => navigation::list_subfolders(f),
                    None => navigation::list_logical_drives(),
                };
                if sidebar_epoch != shared.sidebar_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::SidebarListed {
                    sidebar_epoch,
                    folder,
                    dirs,
                }
            }
            WorkerJob::CountSidebarBatch {
                sidebar_epoch,
                start_index,
                folders,
            } => {
                let mut counts = Vec::with_capacity(folders.len());
                let mut aborted = false;
                let mut yielded_idx = None;

                for (i, f) in folders.iter().enumerate() {
                    if sidebar_epoch != shared.sidebar_epoch.load(AtomicOrdering::Acquire) {
                        aborted = true;
                        break;
                    }
                    // 若有高优先级解码任务在排队，先提交已统计结果并把剩余目录重新放回低优先级队列
                    if i > 0 && has_pending_high_job(&shared) {
                        yielded_idx = Some(i);
                        break;
                    }
                    counts.push(navigation::count_images(f));
                }
                if aborted {
                    continue;
                }
                if let Some(next_i) = yielded_idx {
                    let rem = folders[next_i..].to_vec();
                    let seq = shared.seq.fetch_add(1, AtomicOrdering::Relaxed);
                    if let Ok(mut q) = shared.queue.lock() {
                        if !q.shutdown {
                            q.heap.push(QueuedJob {
                                priority: Priority::Low,
                                seq,
                                job: WorkerJob::CountSidebarBatch {
                                    sidebar_epoch,
                                    start_index: start_index + next_i,
                                    folders: rem,
                                },
                            });
                        }
                    }
                }
                if counts.is_empty() {
                    continue;
                }
                WorkerResult::SidebarCounts {
                    sidebar_epoch,
                    start_index,
                    counts,
                }
            }
            WorkerJob::ListFolderImages {
                epoch,
                probe_epoch,
                folder,
                start_file,
                update_sidebar,
                select_in_sidebar,
            } => {
                let images = navigation::list_images(&folder);
                if let Some(pe) = probe_epoch {
                    if pe != shared.probe_epoch.load(AtomicOrdering::Acquire) {
                        continue;
                    }
                } else if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::FolderImagesListed {
                    epoch,
                    probe_epoch,
                    folder,
                    images,
                    start_file,
                    update_sidebar,
                    select_in_sidebar,
                }
            }
            WorkerJob::FindSiblingFolder {
                epoch,
                current_folder,
                next,
            } => {
                // 自动跳过没有图片的空同级目录，避免翻本卡死
                let target = navigation::find_adjacent_non_empty_sibling(&current_folder, next);
                if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::SiblingFolderFound {
                    epoch,
                    next,
                    target,
                }
            }
            WorkerJob::CopyFullImage { copy_seq, path } => {
                let image = decode_image(&path, 0);
                WorkerResult::FullImageForClipboard { copy_seq, image }
            }
        };

        push_result(&shared, result);
    }

    // 务必在 CoUninitialize 之前释放本线程的 WIC COM 对象
    clear_thread_wic_factory();
    if com_ok {
        unsafe {
            CoUninitialize();
        }
    }
}
