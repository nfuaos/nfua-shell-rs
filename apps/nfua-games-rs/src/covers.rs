//! Asynchronous cover-art / hero / logo / icon decoder with a 48 MB LRU byte budget and
//! non-blocking self-pipe wakeup for the X11 `poll(2)` event loop (zero UI blocking!).

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use image::imageops::FilterType;
use image::GenericImageView;

const MAX_CACHE_BYTES: usize = 48 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoverMode {
    Crop,
    Fit,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub w: u32,
    pub h: u32,
    /// BGRA8 (non-premultiplied alpha in byte 3; opaque images have alpha=255).
    pub bgra: Vec<u8>,
    pub has_alpha: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    w: u32,
    h: u32,
    mode: CoverMode,
}

struct Job {
    key: CacheKey,
}

struct Done {
    key: CacheKey,
    img: Option<DecodedImage>,
}

pub struct CoverLoader {
    cache: HashMap<CacheKey, Option<DecodedImage>>,
    order: VecDeque<CacheKey>,
    cache_bytes: usize,
    pending: HashSet<CacheKey>,
    job_tx: Sender<Job>,
    done_rx: Receiver<Done>,
    wake_rd: RawFd,
    wake_wr: RawFd,
}

impl CoverLoader {
    pub fn new() -> Self {
        let mut fds = [-1i32; 2];
        unsafe {
            libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        let (wake_rd, wake_wr) = (fds[0], fds[1]);

        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Done>();
        let shared_rx = Arc::new(Mutex::new(job_rx));

        for _ in 0..2 {
            let rx = Arc::clone(&shared_rx);
            let tx = done_tx.clone();
            let wfd = wake_wr;
            let _ = thread::Builder::new()
                .name("nfua-games-cover".into())
                .spawn(move || loop {
                    let job = {
                        let Ok(guard) = rx.lock() else { break };
                        guard.recv()
                    };
                    let Ok(job) = job else { break };
                    let img = decode_file(&job.key.path, job.key.w, job.key.h, job.key.mode);
                    let _ = tx.send(Done { key: job.key, img });
                    if wfd >= 0 {
                        let b = [1u8];
                        unsafe {
                            libc::write(wfd, b.as_ptr().cast(), 1);
                        }
                    }
                });
        }

        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            cache_bytes: 0,
            pending: HashSet::new(),
            job_tx,
            done_rx,
            wake_rd,
            wake_wr,
        }
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_rd
    }

    /// Drain completed background decodes into the LRU cache. Returns `true` if any image arrived.
    pub fn poll_completed(&mut self) -> bool {
        if self.wake_rd >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(self.wake_rd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }
        let mut any = false;
        while let Ok(done) = self.done_rx.try_recv() {
            self.pending.remove(&done.key);
            self.insert(done.key, done.img);
            any = true;
        }
        any
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.order.clear();
        self.cache_bytes = 0;
    }

    /// Fetch from cache, or enqueue async background decode (or decode synchronously when `sync == true`).
    pub fn get(
        &mut self,
        path: &Path,
        w: u32,
        h: u32,
        mode: CoverMode,
        sync: bool,
    ) -> Option<&DecodedImage> {
        if w == 0 || h == 0 {
            return None;
        }
        let key = CacheKey {
            path: path.to_path_buf(),
            w,
            h,
            mode,
        };
        if self.cache.contains_key(&key) {
            return self.cache.get(&key).and_then(Option::as_ref);
        }
        if sync {
            let img = decode_file(path, w, h, mode);
            self.insert(key.clone(), img);
            return self.cache.get(&key).and_then(Option::as_ref);
        }
        if self.pending.insert(key.clone()) {
            let _ = self.job_tx.send(Job { key });
        }
        None
    }

    fn insert(&mut self, key: CacheKey, img: Option<DecodedImage>) {
        let bytes = img.as_ref().map(|i| i.bgra.len()).unwrap_or(0);
        if let Some(old) = self.cache.insert(key.clone(), img) {
            if let Some(o) = old {
                self.cache_bytes = self.cache_bytes.saturating_sub(o.bgra.len());
            }
        }
        self.order.push_back(key);
        self.cache_bytes += bytes;
        while self.cache_bytes > MAX_CACHE_BYTES {
            let Some(evict) = self.order.pop_front() else {
                break;
            };
            if let Some(Some(o)) = self.cache.remove(&evict) {
                self.cache_bytes = self.cache_bytes.saturating_sub(o.bgra.len());
            }
        }
    }
}

impl Drop for CoverLoader {
    fn drop(&mut self) {
        if self.wake_rd >= 0 {
            unsafe {
                libc::close(self.wake_rd);
            }
        }
        if self.wake_wr >= 0 {
            unsafe {
                libc::close(self.wake_wr);
            }
        }
    }
}

/// Scaled length in `1..=target` (never panics, even for a 0 px target).
fn fit_len(v: f32, target: u32) -> u32 {
    let hi = i32::try_from(target).unwrap_or(i32::MAX);
    nfua_common_rs::scrollbar::clamp_len(v.round() as i32, 1, hi) as u32
}

pub fn decode_file(path: &Path, target_w: u32, target_h: u32, mode: CoverMode) -> Option<DecodedImage> {
    let im = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let (sw, sh) = im.dimensions();
    if sw == 0 || sh == 0 || target_w == 0 || target_h == 0 {
        return None;
    }
    let resized = match mode {
        CoverMode::Crop => {
            let fx = target_w as f32 / sw as f32;
            let fy = target_h as f32 / sh as f32;
            let f = fx.max(fy);
            let rw = ((sw as f32 * f).round() as u32).max(target_w);
            let rh = ((sh as f32 * f).round() as u32).max(target_h);
            let scaled = im.resize_exact(rw, rh, FilterType::Triangle);
            let cx = rw.saturating_sub(target_w) / 2;
            let cy = rh.saturating_sub(target_h) / 2;
            scaled.crop_imm(cx, cy, target_w, target_h).to_rgba8()
        }
        CoverMode::Fit => {
            let fx = target_w as f32 / sw as f32;
            let fy = target_h as f32 / sh as f32;
            let f = fx.min(fy);
            let rw = fit_len(sw as f32 * f, target_w);
            let rh = fit_len(sh as f32 * f, target_h);
            im.resize_exact(rw, rh, FilterType::Triangle).to_rgba8()
        }
    };
    let (w, h) = resized.dimensions();
    let raw = resized.into_raw();
    let mut bgra = vec![0u8; raw.len()];
    let mut has_alpha = false;
    for (s, d) in raw.chunks_exact(4).zip(bgra.chunks_exact_mut(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
        if s[3] != 255 {
            has_alpha = true;
        }
    }
    Some(DecodedImage {
        w,
        h,
        bgra,
        has_alpha,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_len_never_panics_on_zero_or_huge_targets() {
        assert_eq!(fit_len(50.4, 100), 50);
        assert_eq!(fit_len(0.2, 100), 1);
        assert_eq!(fit_len(500.0, 100), 100);
        assert_eq!(fit_len(10.0, 0), 1);
        assert_eq!(fit_len(f32::NAN, 10), 1);
    }

    #[test]
    fn decode_rejects_garbage_and_zero_targets() {
        let dir = std::env::temp_dir().join(format!("nfua-games-cover-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("bad.png");
        std::fs::write(&bad, b"\x89PNG\r\n\x1a\ntruncated").unwrap();
        assert!(decode_file(&bad, 10, 10, CoverMode::Fit).is_none());
        assert!(decode_file(&dir.join("missing.png"), 10, 10, CoverMode::Crop).is_none());
        let ok = dir.join("ok.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255])).save(&ok).unwrap();
        assert!(decode_file(&ok, 0, 10, CoverMode::Fit).is_none());
        assert!(decode_file(&ok, 10, 0, CoverMode::Crop).is_none());
        let img = decode_file(&ok, 2, 2, CoverMode::Fit).unwrap();
        assert_eq!((img.w, img.h), (2, 1));
        assert_eq!(&img.bgra[..4], &[3, 2, 1, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
