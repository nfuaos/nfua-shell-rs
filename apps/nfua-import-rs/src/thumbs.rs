//! Background photo thumbnail loader matching `nfua_import/ui/app.py` (`Thumbs`).
//!
//! - Local photos: decoded directly via `image` crate (JPEG/PNG/WebP/GIF/BMP), falling back to EXIF thumbnail.
//! - Phone/camera photos <= 1536 KiB: read whole via `gioio::read`.
//! - Larger remote photos: reads first 256 KiB via `gioio::head` and extracts EXIF JPEG thumbnail.
//! - Produces centered square `IconPixmap` of exact physical `thumb_px × thumb_px` size.

use crate::gioio;
use crate::media::{self, ScannedFile};
use crate::sha256::open_nofollow;
use image::imageops::FilterType;
use nfua_common_rs::icon_loader::IconPixmap;
use std::io::Read;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

pub const THUMB_LOGICAL: i32 = 96;
const SMALL_BYTES: u64 = 1536 * 1024;

pub struct ThumbJob {
    pub gen: u64,
    pub key: String,
    pub file: ScannedFile,
    pub target_px: u32,
}

pub struct ThumbResult {
    pub gen: u64,
    pub key: String,
    pub pixmap: IconPixmap,
}

pub struct ThumbLoader {
    gen: Arc<AtomicU64>,
    tx: Option<Sender<Option<ThumbJob>>>,
    rx: Receiver<ThumbResult>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ThumbLoader {
    pub fn new(wake_write_fd: RawFd) -> Self {
        let gen = Arc::new(AtomicU64::new(0));
        let (job_tx, job_rx) = mpsc::channel::<Option<ThumbJob>>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();
        let gen_bg = Arc::clone(&gen);

        let handle = thread::spawn(move || {
            while let Ok(Some(job)) = job_rx.recv() {
                if job.gen != gen_bg.load(Ordering::Acquire) {
                    continue;
                }
                if let Some(pix) = load_thumb(&job.file, job.target_px) {
                    nfua_common_rs::shm_surface::trim_heap();
                    if job.gen == gen_bg.load(Ordering::Acquire) {
                        let _ = res_tx.send(ThumbResult {
                            gen: job.gen,
                            key: job.key,
                            pixmap: pix,
                        });
                        let byte = [1u8];
                        unsafe {
                            libc::write(wake_write_fd, byte.as_ptr().cast(), 1);
                        }
                    }
                }
            }
        });

        Self {
            gen,
            tx: Some(job_tx),
            rx: res_rx,
            handle: Some(handle),
        }
    }

    pub fn current_gen(&self) -> u64 {
        self.gen.load(Ordering::Acquire)
    }

    pub fn clear(&self) -> u64 {
        self.gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn want(&self, key: String, file: ScannedFile, target_px: u32) {
        let g = self.current_gen();
        if let Some(ref tx) = self.tx {
            let _ = tx.send(Some(ThumbJob {
                gen: g,
                key,
                file,
                target_px,
            }));
        }
    }

    pub fn drain_ready(&self) -> Vec<ThumbResult> {
        let cur = self.current_gen();
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            if r.gen == cur {
                out.push(r);
            }
        }
        out
    }

    pub fn stop(&mut self) {
        self.clear();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(None);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ThumbLoader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn decode_and_fit_square(bytes: &[u8], target_px: u32) -> Option<IconPixmap> {
    let img = image::load_from_memory(bytes).ok()?;
    let sz = target_px.clamp(32, 384);
    let resized = img.resize(sz, sz, FilterType::Triangle).to_rgba8();
    let rw = resized.width();
    let rh = resized.height();
    let ox = (sz.saturating_sub(rw)) / 2;
    let oy = (sz.saturating_sub(rh)) / 2;
    let mut out = vec![0u8; (sz as usize) * (sz as usize) * 4];
    for y in 0..rh {
        let src_row = (y as usize) * (rw as usize) * 4;
        let dst_row = ((oy + y) as usize) * (sz as usize) * 4 + (ox as usize) * 4;
        let row_len = (rw as usize) * 4;
        out[dst_row..dst_row + row_len]
            .copy_from_slice(&resized.as_raw()[src_row..src_row + row_len]);
    }
    Some(IconPixmap {
        w: sz,
        h: sz,
        rgba: out,
    })
}

pub fn load_thumb(f: &ScannedFile, target_px: u32) -> Option<IconPixmap> {
    if let Some(ref path) = f.path {
        if let Ok(mut fh) = open_nofollow(path) {
            let mut data = Vec::new();
            // Cap direct full-file read to 24 MiB to stay low-RAM on huge RAWs
            let mut limited = fh.by_ref().take(24 * 1024 * 1024);
            if limited.read_to_end(&mut data).is_ok() {
                if let Some(pix) = decode_and_fit_square(&data, target_px) {
                    return Some(pix);
                }
                if let Some(thumb) = media::exif_thumb(&data[..data.len().min(256 * 1024)]) {
                    return decode_and_fit_square(thumb, target_px);
                }
            }
        }
        return None;
    }

    if f.size > 0 && f.size <= SMALL_BYTES {
        if let Ok(bytes) = gioio::read(&f.uri) {
            if let Some(pix) = decode_and_fit_square(&bytes, target_px) {
                return Some(pix);
            }
        }
        return None;
    }

    if let Ok(head) = gioio::head(&f.uri, 256 * 1024) {
        if let Some(thumb) = media::exif_thumb(&head) {
            return decode_and_fit_square(thumb, target_px);
        }
    }
    None
}
