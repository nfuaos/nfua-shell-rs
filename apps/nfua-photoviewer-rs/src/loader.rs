//! Asynchronous 2-lane background media decoder, neighbor prefetcher (`+1`, `-1`, `+2`, `-2`),
//! bounded LRU decoded-image cache, and non-blocking thumbnail / `ffprobe` worker.
//!
//! - **Lane A (Primary Current Decode):** Always jumps straight to the newest `generation: u64`,
//!   cancelling superseded mid-flight queue items so held `Left`/`Right` keys NEVER freeze!
//! - **Lane B (Prefetch + Thumbnails + Video Info):** Populates the LRU cache ahead of time and
//!   decodes filmstrip thumbnails + `ffprobe` metadata without ever blocking the X11 UI thread.
//! - Uses a non-blocking wakeup pipe (`RawFd`) integrated directly into `libc::poll` for
//!   sub-millisecond event-loop wakeup with 0% idle polling.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, UNIX_EPOCH};

use crate::media::{
    decode_image_file, is_video_path, make_thumbnail, probe_video_info, read_camera_info,
    CameraInfo, DecodedImage, ThumbPixmap, VideoInfo,
};

const LRU_MAX_ENTRIES: usize = 12;
const LRU_MAX_BYTES: usize = 320 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime_ns: u128,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let m = fs::metadata(path).ok()?;
    let mtime_ns = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        mtime_ns,
        len: m.len(),
    })
}

fn image_bytes(img: &DecodedImage) -> usize {
    let mut n = img.rgba.len();
    for m in &img.mips {
        n += m.rgba.len();
    }
    for f in &img.frames {
        n += f.rgba.len();
    }
    n
}

#[derive(Clone)]
pub struct CachedMedia {
    stamp: Option<FileStamp>,
    bytes: usize,
    pub image: DecodedImage,
    pub camera: CameraInfo,
}

struct LruCache {
    map: HashMap<PathBuf, CachedMedia>,
    order: VecDeque<PathBuf>,
    total_bytes: usize,
}

impl LruCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&mut self, path: &Path) -> Option<(DecodedImage, CameraInfo)> {
        let cur_stamp = file_stamp(path);
        let valid = self
            .map
            .get(path)
            .is_some_and(|e| e.stamp == cur_stamp);
        if !valid {
            self.remove(path);
            return None;
        }
        // Promote to MRU
        if let Some(pos) = self.order.iter().position(|p| p == path) {
            if let Some(p) = self.order.remove(pos) {
                self.order.push_back(p);
            }
        }
        self.map
            .get(path)
            .map(|e| (e.image.clone(), e.camera.clone()))
    }

    fn contains_fresh(&self, path: &Path) -> bool {
        let cur_stamp = file_stamp(path);
        self.map.get(path).is_some_and(|e| e.stamp == cur_stamp)
    }

    fn put(&mut self, path: PathBuf, img: DecodedImage, camera: CameraInfo) {
        let bytes = image_bytes(&img);
        let stamp = file_stamp(&path);
        self.remove(&path);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.order.push_back(path.clone());
        self.map.insert(
            path,
            CachedMedia {
                stamp,
                bytes,
                image: img,
                camera,
            },
        );
        while self.order.len() > LRU_MAX_ENTRIES
            || (self.order.len() > 2 && self.total_bytes > LRU_MAX_BYTES)
        {
            if let Some(old) = self.order.pop_front() {
                if let Some(evicted) = self.map.remove(&old) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
                }
            } else {
                break;
            }
        }
    }

    fn remove(&mut self, path: &Path) {
        if let Some(evicted) = self.map.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
        }
        if let Some(pos) = self.order.iter().position(|p| p == path) {
            self.order.remove(pos);
        }
    }
}

pub type CurrentDecodeResult = Result<(DecodedImage, CameraInfo, f64), String>;

pub enum LoaderEvent {
    Current {
        gen: u64,
        path: PathBuf,
        result: Box<CurrentDecodeResult>,
    },
    VideoInfo {
        gen: u64,
        path: PathBuf,
        info: Option<VideoInfo>,
    },
    Thumb {
        path: PathBuf,
        thumb: Option<ThumbPixmap>,
    },
}

enum BgJob {
    Prefetch { gen: u64, path: PathBuf },
    VideoInfo { gen: u64, path: PathBuf },
    Thumb { path: PathBuf, box_w: u32, box_h: u32 },
}

struct SharedState {
    shutdown: AtomicBool,
    latest_gen: AtomicU64,
    cache: Mutex<LruCache>,
    results: Mutex<VecDeque<LoaderEvent>>,
    primary_slot: Mutex<Option<(u64, PathBuf)>>,
    primary_cv: Condvar,
    bg_queue: Mutex<VecDeque<BgJob>>,
    bg_cv: Condvar,
    inflight_thumbs: Mutex<HashSet<PathBuf>>,
    wake_w: RawFd,
}

impl SharedState {
    fn notify_ui(&self) {
        let byte: u8 = 1;
        unsafe {
            let _ = libc::write(self.wake_w, &byte as *const u8 as *const libc::c_void, 1);
        }
    }

    fn push_event(&self, ev: LoaderEvent) {
        if let Ok(mut q) = self.results.lock() {
            q.push_back(ev);
        }
        self.notify_ui();
    }
}

pub struct MediaLoader {
    shared: Arc<SharedState>,
    wake_r: RawFd,
    primary_thread: Option<JoinHandle<()>>,
    bg_thread: Option<JoinHandle<()>>,
}

impl MediaLoader {
    pub fn new() -> Self {
        let mut fds = [0 as libc::c_int; 2];
        unsafe {
            if libc::pipe(fds.as_mut_ptr()) == 0 {
                for fd in fds {
                    let flags = libc::fcntl(fd, libc::F_GETFL);
                    if flags >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                    }
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            } else {
                fds = [-1, -1];
            }
        }
        let shared = Arc::new(SharedState {
            shutdown: AtomicBool::new(false),
            latest_gen: AtomicU64::new(0),
            cache: Mutex::new(LruCache::new()),
            results: Mutex::new(VecDeque::new()),
            primary_slot: Mutex::new(None),
            primary_cv: Condvar::new(),
            bg_queue: Mutex::new(VecDeque::new()),
            bg_cv: Condvar::new(),
            inflight_thumbs: Mutex::new(HashSet::new()),
            wake_w: fds[1],
        });

        let s_primary = Arc::clone(&shared);
        let primary_thread = thread::Builder::new()
            .name("pv-decode".into())
            .spawn(move || primary_worker_loop(s_primary))
            .ok();

        let s_bg = Arc::clone(&shared);
        let bg_thread = thread::Builder::new()
            .name("pv-prefetch".into())
            .spawn(move || bg_worker_loop(s_bg))
            .ok();

        Self {
            shared,
            wake_r: fds[0],
            primary_thread,
            bg_thread,
        }
    }

    pub fn wakeup_fd(&self) -> RawFd {
        self.wake_r
    }

    pub fn drain_wakeup(&self) {
        if self.wake_r < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.wake_r, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn set_latest_gen(&self, gen: u64) {
        self.shared.latest_gen.store(gen, Ordering::SeqCst);
    }

    pub fn cache_get(&self, path: &Path) -> Option<(DecodedImage, CameraInfo)> {
        self.shared.cache.lock().ok()?.get(path)
    }

    pub fn cache_put(&self, path: PathBuf, img: DecodedImage, camera: CameraInfo) {
        if let Ok(mut c) = self.shared.cache.lock() {
            c.put(path, img, camera);
        }
    }

    pub fn cache_invalidate(&self, path: &Path) {
        if let Ok(mut c) = self.shared.cache.lock() {
            c.remove(path);
        }
        if let Ok(mut inf) = self.shared.inflight_thumbs.lock() {
            inf.remove(path);
        }
    }

    pub fn request_current(&self, gen: u64, path: PathBuf) {
        self.shared.latest_gen.store(gen, Ordering::SeqCst);
        if let Ok(mut slot) = self.shared.primary_slot.lock() {
            *slot = Some((gen, path));
            self.shared.primary_cv.notify_one();
        }
    }

    pub fn request_prefetch(&self, gen: u64, paths: Vec<PathBuf>) {
        if let Ok(mut q) = self.shared.bg_queue.lock() {
            // Drop stale prefetch jobs from older generations immediately!
            q.retain(|j| match j {
                BgJob::Prefetch { gen: g, .. } => *g == gen,
                _ => true,
            });
            for p in paths {
                if is_video_path(&p) {
                    continue;
                }
                let already = self
                    .shared
                    .cache
                    .lock()
                    .map(|c| c.contains_fresh(&p))
                    .unwrap_or(false);
                if !already {
                    q.push_back(BgJob::Prefetch { gen, path: p });
                }
            }
            self.shared.bg_cv.notify_one();
        }
    }

    pub fn request_video_info(&self, gen: u64, path: PathBuf) {
        if let Ok(mut q) = self.shared.bg_queue.lock() {
            // Prioritize video info at the front of the background queue
            q.push_front(BgJob::VideoInfo { gen, path });
            self.shared.bg_cv.notify_one();
        }
    }

    pub fn request_thumb(&self, path: PathBuf, box_w: u32, box_h: u32) {
        if let Ok(mut inf) = self.shared.inflight_thumbs.lock() {
            if !inf.insert(path.clone()) {
                return;
            }
        }
        if let Ok(mut q) = self.shared.bg_queue.lock() {
            if q.len() < 128 {
                q.push_back(BgJob::Thumb { path, box_w, box_h });
                self.shared.bg_cv.notify_one();
            } else if let Ok(mut inf) = self.shared.inflight_thumbs.lock() {
                inf.remove(&path);
            }
        }
    }

    pub fn poll_results(&self) -> Vec<LoaderEvent> {
        self.drain_wakeup();
        let mut out = Vec::new();
        if let Ok(mut q) = self.shared.results.lock() {
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        out
    }
}

impl Drop for MediaLoader {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.primary_cv.notify_all();
        self.shared.bg_cv.notify_all();
        if let Some(h) = self.primary_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.bg_thread.take() {
            let _ = h.join();
        }
        unsafe {
            if self.wake_r >= 0 {
                libc::close(self.wake_r);
            }
            if self.shared.wake_w >= 0 {
                libc::close(self.shared.wake_w);
            }
        }
    }
}

fn primary_worker_loop(shared: Arc<SharedState>) {
    loop {
        let req = {
            let Ok(mut slot) = shared.primary_slot.lock() else {
                return;
            };
            while slot.is_none() && !shared.shutdown.load(Ordering::SeqCst) {
                slot = match shared.primary_cv.wait(slot) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if shared.shutdown.load(Ordering::SeqCst) {
                return;
            }
            slot.take()
        };
        let Some((gen, path)) = req else {
            continue;
        };
        if gen < shared.latest_gen.load(Ordering::SeqCst) {
            continue;
        }
        // Check LRU cache first (prefetch worker may have just finished it!)
        if let Ok(mut c) = shared.cache.lock() {
            if let Some((img, cam)) = c.get(&path) {
                shared.push_event(LoaderEvent::Current {
                    gen,
                    path,
                    result: Box::new(Ok((img, cam, 0.0))),
                });
                continue;
            }
        }
        let t0 = Instant::now();
        let res = decode_image_file(&path).map(|img| {
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let cam = read_camera_info(&path);
            (img, cam, ms)
        });
        if let Ok((ref img, ref cam, _)) = res {
            if let Ok(mut c) = shared.cache.lock() {
                c.put(path.clone(), img.clone(), cam.clone());
            }
        }
        // Only deliver to UI if still the latest generation (stale decodes stay cached in LRU!)
        if gen == shared.latest_gen.load(Ordering::SeqCst) {
            shared.push_event(LoaderEvent::Current {
                gen,
                path,
                result: Box::new(res),
            });
        }
    }
}

fn bg_worker_loop(shared: Arc<SharedState>) {
    loop {
        let job = {
            let Ok(mut q) = shared.bg_queue.lock() else {
                return;
            };
            while q.is_empty() && !shared.shutdown.load(Ordering::SeqCst) {
                q = match shared.bg_cv.wait(q) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if shared.shutdown.load(Ordering::SeqCst) {
                return;
            }
            q.pop_front()
        };
        let Some(job) = job else {
            continue;
        };
        match job {
            BgJob::Prefetch { gen, path } => {
                if gen < shared.latest_gen.load(Ordering::SeqCst) {
                    continue;
                }
                let already = shared
                    .cache
                    .lock()
                    .map(|c| c.contains_fresh(&path))
                    .unwrap_or(false);
                if already {
                    continue;
                }
                if let Ok(img) = decode_image_file(&path) {
                    let cam = read_camera_info(&path);
                    if let Ok(mut c) = shared.cache.lock() {
                        c.put(path, img, cam);
                    }
                }
            }
            BgJob::VideoInfo { gen, path } => {
                if gen < shared.latest_gen.load(Ordering::SeqCst) {
                    continue;
                }
                let info = probe_video_info(&path);
                if gen == shared.latest_gen.load(Ordering::SeqCst) {
                    shared.push_event(LoaderEvent::VideoInfo { gen, path, info });
                }
            }
            BgJob::Thumb { path, box_w, box_h } => {
                let thumb = make_thumbnail(&path, box_w, box_h);
                if let Ok(mut inf) = shared.inflight_thumbs.lock() {
                    inf.remove(&path);
                }
                shared.push_event(LoaderEvent::Thumb { path, thumb });
            }
        }
    }
}
