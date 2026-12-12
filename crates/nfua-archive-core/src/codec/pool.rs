//! Worker threads that compress independent blocks, with the results written back in order.
//! At most `2 * threads` blocks are in flight, so memory stays bounded.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

/// One block of work.
pub(super) struct Job {
    pub idx: u64,
    /// `data[..dict]` is context from before the block, `data[dict..]` the block itself.
    pub data: Vec<u8>,
    pub dict: usize,
    pub last: bool,
}

pub(super) type Work = Arc<dyn Fn(&Job) -> io::Result<Vec<u8>> + Send + Sync>;

type Done = (u64, io::Result<Vec<u8>>);

pub(super) struct Pool {
    jobs: Option<mpsc::SyncSender<Job>>,
    results: mpsc::Receiver<Done>,
    workers: Vec<thread::JoinHandle<()>>,
    submitted: u64,
    written: u64,
    ready: BTreeMap<u64, Vec<u8>>,
    limit: u64,
}

impl Pool {
    pub(super) fn new(threads: usize, work: Work) -> io::Result<Self> {
        let threads = threads.max(1);
        let limit = threads * 2;
        let (jtx, jrx) = mpsc::sync_channel::<Job>(limit);
        let jrx = Arc::new(Mutex::new(jrx));
        let (rtx, rrx) = mpsc::channel::<Done>();
        let mut pool = Self {
            jobs: Some(jtx),
            results: rrx,
            workers: Vec::with_capacity(threads),
            submitted: 0,
            written: 0,
            ready: BTreeMap::new(),
            limit: limit as u64,
        };
        for i in 0..threads {
            let jrx = Arc::clone(&jrx);
            let rtx = rtx.clone();
            let work = Arc::clone(&work);
            let h = thread::Builder::new().name(format!("nfua-pack-{i}")).spawn(move || loop {
                let job = match jrx.lock() {
                    Ok(rx) => rx.recv(),
                    Err(_) => break,
                };
                let Ok(job) = job else { break };
                let r = catch_unwind(AssertUnwindSafe(|| work(&job)))
                    .unwrap_or_else(|_| Err(io::Error::other("a compression thread failed")));
                if rtx.send((job.idx, r)).is_err() {
                    break;
                }
            })?;
            pool.workers.push(h);
        }
        Ok(pool)
    }

    /// Queue a block; finished blocks are written to `out` in order meanwhile.
    pub(super) fn submit(&mut self, data: Vec<u8>, dict: usize, last: bool, out: &mut dyn Write) -> io::Result<()> {
        while self.submitted - self.written >= self.limit {
            self.write_next(out)?;
        }
        let job = Job { idx: self.submitted, data, dict, last };
        let tx = self.jobs.as_ref().ok_or_else(|| io::Error::other("the compressor is closed"))?;
        tx.send(job).map_err(|_| io::Error::other("the compression threads stopped"))?;
        self.submitted += 1;
        self.write_ready(out)
    }

    /// Write every block that is queued.
    pub(super) fn finish(&mut self, out: &mut dyn Write) -> io::Result<()> {
        while self.written < self.submitted {
            self.write_next(out)?;
        }
        Ok(())
    }

    /// Wait for the next block in order and write it.
    fn write_next(&mut self, out: &mut dyn Write) -> io::Result<()> {
        loop {
            if let Some(v) = self.ready.remove(&self.written) {
                self.written += 1;
                return out.write_all(&v);
            }
            let (i, r) = self.results.recv().map_err(|_| io::Error::other("the compression threads stopped"))?;
            self.ready.insert(i, r?);
        }
    }

    /// Write the blocks that are already done, without waiting.
    fn write_ready(&mut self, out: &mut dyn Write) -> io::Result<()> {
        while let Ok((i, r)) = self.results.try_recv() {
            self.ready.insert(i, r?);
        }
        while let Some(v) = self.ready.remove(&self.written) {
            self.written += 1;
            out.write_all(&v)?;
        }
        Ok(())
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // Closing the queue ends every worker once its current block is done.
        self.jobs = None;
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}
