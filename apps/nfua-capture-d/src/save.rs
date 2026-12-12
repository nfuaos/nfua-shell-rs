//! Clip and screenshot writing, off the encode threads: ONE writer thread for the whole daemon
//! with a short queue. A save in progress pins at most its own snapshot (packets shared with the
//! replay ring) and streams the MP4 straight into its temp file; a burst of save requests beyond
//! the queue is refused with a message instead of piling up full clips in memory.

use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};

use nfua_capture_proto::sock;
use nfua_mux::ring::Snapshot;
use nfua_mux::TrackSpec;

use crate::shot::{self, PixelLayout};
use crate::worker::{clip_name, lower_io_priority, Note};

/// Jobs waiting behind the one being written.
const QUEUE: usize = 2;

pub enum What {
    /// An Instant Replay clip (MP4).
    Clip { tracks: Vec<TrackSpec>, snap: Snapshot, dir: PathBuf, game: String },
    /// A lossless screenshot (PNG) from read-back pixels.
    Shot { px: Vec<u8>, w: u32, h: u32, layout: PixelLayout, dir: PathBuf, game: String },
}

pub struct Job {
    pub what: What,
    pub notes: Sender<Note>,
    pub notify_fd: i32,
}

fn queue() -> Option<SyncSender<Job>> {
    static Q: OnceLock<Mutex<Option<SyncSender<Job>>>> = OnceLock::new();
    let m = Q.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(QUEUE);
        let ok = std::thread::Builder::new()
            .name("nfua-capture-save".into())
            .spawn(move || {
                lower_io_priority();
                while let Ok(j) = rx.recv() {
                    run(j);
                }
            })
            .is_ok();
        Mutex::new(ok.then_some(tx))
    });
    m.lock().ok()?.clone()
}

/// Queue a job. `false` = the writer is busy with a full queue (the job is dropped, the caller
/// tells the user).
pub fn submit(job: Job) -> bool {
    let Some(q) = queue() else { return false };
    !matches!(q.try_send(job), Err(TrySendError::Full(_) | TrySendError::Disconnected(_)))
}

fn run(j: Job) {
    let n = match j.what {
        What::Clip { tracks, snap, dir, game } => {
            let stamp = shot::local_stamp().1;
            let r = shot::write_new_file_with(
                &dir,
                |n| clip_name(&game, "Replay", &stamp, n, "mp4"),
                |f| {
                    let mut w = BufWriter::with_capacity(1 << 20, f);
                    nfua_mux::mp4::write_mp4(&mut w, &tracks, &snap.packets, snap.start_ns)?;
                    w.flush()
                },
            );
            match r {
                Ok(p) => Note::Saved(p),
                Err(e) => Note::Error(format!("Replay not saved: {e}")),
            }
        }
        What::Shot { px, w, h, layout, dir, game } => match shot::encode_png(&px, w, h, layout, &game) {
            Ok(png) => match shot::write_new_file(&dir, |n| shot::snip_name(&shot::local_stamp().0, n), &png) {
                Ok(p) => Note::Shot(p),
                Err(e) => Note::Error(format!("Screenshot not saved: {e}")),
            },
            Err(e) => Note::Error(format!("Screenshot not saved: {e}")),
        },
    };
    if j.notes.send(n).is_ok() {
        sock::ring(j.notify_fd);
    }
}
