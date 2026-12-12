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
use crate::header_probe::probe_image_size;
use crate::navigation;

/// 后台任务完成后向主窗口投递的自定义消息（零轮询、即时唤醒消息循环）。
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
        folder: PathBuf,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
        ignore_if_empty: bool,
    },
    FindSiblingFolder {
        epoch: u64,
        current_folder: PathBuf,
        next: bool,
    },
    CopyFullImage {
        path: PathBuf,
    },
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
        folder: PathBuf,
        images: Vec<PathBuf>,
        start_file: Option<PathBuf>,
        update_sidebar: bool,
        select_in_sidebar: bool,
        ignore_if_empty: bool,
    },
    SiblingFolderFound {
        epoch: u64,
        next: bool,
        target: Option<PathBuf>,
    },
    FullImageForClipboard {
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
        // 高优先级先出；同优先级先进先出（小 seq 优先）
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct SharedState {
    queue: Mutex<BinaryHeap<QueuedJob>>,
    cv: Condvar,
    results: Mutex<VecDeque<WorkerResult>>,
    shutdown: AtomicBool,
    load_epoch: AtomicU64,
    sidebar_epoch: AtomicU64,
    seq: AtomicU64,
    hwnd_raw: isize,
}

/// 优先级后台线程池：高优先级解码当前可见页，普通优先级预加载，低优先级探测尺寸与统计侧栏张数。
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
            queue: Mutex::new(BinaryHeap::new()),
            cv: Condvar::new(),
            results: Mutex::new(VecDeque::new()),
            shutdown: AtomicBool::new(false),
            load_epoch: AtomicU64::new(1),
            sidebar_epoch: AtomicU64::new(1),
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
    }

    pub fn set_sidebar_epoch(&self, epoch: u64) {
        self.shared
            .sidebar_epoch
            .store(epoch, AtomicOrdering::Release);
    }

    pub fn submit(&self, priority: Priority, job: WorkerJob) {
        let seq = self.shared.seq.fetch_add(1, AtomicOrdering::Relaxed);
        if let Ok(mut q) = self.shared.queue.lock() {
            q.push(QueuedJob { priority, seq, job });
            self.shared.cv.notify_one();
        }
    }

    pub fn drain_results(&self) -> Vec<WorkerResult> {
        let mut out = Vec::new();
        if let Ok(mut r) = self.shared.results.lock() {
            while let Some(item) = r.pop_front() {
                out.push(item);
            }
        }
        out
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, AtomicOrdering::SeqCst);
        self.shared.cv.notify_all();
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(shared: Arc<SharedState>) {
    // 每个工作线程初始化一次 COM MTA，供 WIC 兜底解码与尺寸探测使用
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    loop {
        let job = {
            let mut q = match shared.queue.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            while q.is_empty() && !shared.shutdown.load(AtomicOrdering::Acquire) {
                q = match shared.cv.wait(q) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if shared.shutdown.load(AtomicOrdering::Acquire) {
                break;
            }
            q.pop()
        };

        let Some(QueuedJob { job, .. }) = job else {
            continue;
        };

        // 过期 epoch 任务直接 O(1) 跳过，避免切目录后浪费 CPU
        let cur_load = shared.load_epoch.load(AtomicOrdering::Acquire);
        let cur_sidebar = shared.sidebar_epoch.load(AtomicOrdering::Acquire);

        let result = match job {
            WorkerJob::DecodeImage {
                epoch,
                page_index,
                path,
                max_width,
                for_image_mode,
            } => {
                if epoch != cur_load {
                    continue;
                }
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
            WorkerJob::MeasureHeader {
                epoch,
                page_index,
                path,
            } => {
                if epoch != cur_load {
                    continue;
                }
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
                if sidebar_epoch != cur_sidebar {
                    continue;
                }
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
                if sidebar_epoch != cur_sidebar {
                    continue;
                }
                let mut counts = Vec::with_capacity(folders.len());
                let mut aborted = false;
                for f in &folders {
                    if sidebar_epoch != shared.sidebar_epoch.load(AtomicOrdering::Acquire)
                        || shared.shutdown.load(AtomicOrdering::Acquire)
                    {
                        aborted = true;
                        break;
                    }
                    counts.push(navigation::count_images(f));
                }
                if aborted {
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
                folder,
                start_file,
                update_sidebar,
                select_in_sidebar,
                ignore_if_empty,
            } => {
                if epoch != cur_load {
                    continue;
                }
                let images = navigation::list_images(&folder);
                if epoch != shared.load_epoch.load(AtomicOrdering::Acquire) {
                    continue;
                }
                WorkerResult::FolderImagesListed {
                    epoch,
                    folder,
                    images,
                    start_file,
                    update_sidebar,
                    select_in_sidebar,
                    ignore_if_empty,
                }
            }
            WorkerJob::FindSiblingFolder {
                epoch,
                current_folder,
                next,
            } => {
                if epoch != cur_load {
                    continue;
                }
                let target = if next {
                    navigation::get_next_sibling_folder(&current_folder)
                } else {
                    navigation::get_prev_sibling_folder(&current_folder)
                };
                WorkerResult::SiblingFolderFound {
                    epoch,
                    next,
                    target,
                }
            }
            WorkerJob::CopyFullImage { path } => {
                let image = decode_image(&path, 0);
                WorkerResult::FullImageForClipboard { image }
            }
        };

        if let Ok(mut r) = shared.results.lock() {
            r.push_back(result);
        }
        unsafe {
            let hwnd = HWND(shared.hwnd_raw as *mut std::ffi::c_void);
            let _ = PostMessageW(hwnd, WM_APP_WORKER_READY, WPARAM(0), LPARAM(0));
        }
    }

    unsafe {
        CoUninitialize();
    }
}
