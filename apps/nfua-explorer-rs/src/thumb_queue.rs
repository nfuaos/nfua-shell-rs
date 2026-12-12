//! Viewport-first thumbnail work queue.
//!
//! Large picture folders (thousands of screenshots) used to feed a plain FIFO channel: every
//! cell that was ever painted queued a decode, so after a fast scroll the workers kept chewing
//! through hundreds of cells that had already left the screen while the cells the user was
//! actually looking at waited at the back of the line.
//!
//! `ThumbQueue` fixes that with three rules:
//! - **Newest first (LIFO).** Every request (and every repaint of a still-pending cell, via
//!   [`ThumbQueue::push`] on an existing key) gets a fresh sequence number; workers always pop the
//!   highest one, so whatever is on screen *now* decodes before anything painted earlier.
//! - **Generations.** [`ThumbQueue::cancel_all`] (folder change, view change, refresh) bumps the
//!   generation and empties the queue at once. Jobs already inside a worker carry their old
//!   generation and are discarded by [`ThumbQueue::is_current`].
//! - **Frame pruning + a hard cap.** Each request is stamped with the paint frame that asked for
//!   it. [`ThumbQueue::prune_before`] drops cells nobody painted recently (scrolled far away), and
//!   the cap evicts the oldest entries if a single frame somehow requests more than it can hold.
//!
//! Evicted keys are handed back to the caller so it can forget them as "pending" and request them
//! again if they scroll back into view.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Condvar, Mutex, MutexGuard};

/// A job handed to a worker thread.
#[derive(Debug)]
pub struct ThumbJob<K, T> {
    pub gen_id: u64,
    pub key: K,
    pub payload: T,
}

struct Slot<T> {
    seq: u64,
    frame: u64,
    payload: T,
}

struct State<K, T> {
    gen_id: u64,
    seq: u64,
    closed: bool,
    items: HashMap<K, Slot<T>>,
}

pub struct ThumbQueue<K, T> {
    cap: usize,
    state: Mutex<State<K, T>>,
    ready: Condvar,
}

impl<K: Eq + Hash + Clone, T> ThumbQueue<K, T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            state: Mutex::new(State {
                gen_id: 1,
                seq: 0,
                closed: false,
                items: HashMap::new(),
            }),
            ready: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<K, T>> {
        // A panicking worker must never take thumbnails down for the whole session.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue (or re-prioritise) `key` for the current generation.
    ///
    /// If the key is already queued its payload is kept and only its priority and frame stamp are
    /// refreshed, moving it to the front. Returns the keys evicted to respect the cap.
    pub fn push(&self, key: K, payload: T, frame: u64) -> Vec<K> {
        let mut st = self.lock();
        if st.closed {
            return Vec::new();
        }
        st.seq += 1;
        let seq = st.seq;
        match st.items.get_mut(&key) {
            Some(slot) => {
                slot.seq = seq;
                slot.frame = slot.frame.max(frame);
            }
            None => {
                st.items.insert(key, Slot { seq, frame, payload });
            }
        }
        let mut evicted = Vec::new();
        while st.items.len() > self.cap {
            let Some(oldest) = st.items.iter().min_by_key(|(_, s)| s.seq).map(|(k, _)| k.clone()) else {
                break;
            };
            st.items.remove(&oldest);
            evicted.push(oldest);
        }
        drop(st);
        self.ready.notify_one();
        evicted
    }

    /// Move an already-queued key to the front. Returns `false` if it is not queued
    /// (already taken by a worker, finished, or evicted).
    pub fn touch(&self, key: &K, frame: u64) -> bool {
        let mut st = self.lock();
        st.seq += 1;
        let seq = st.seq;
        match st.items.get_mut(key) {
            Some(slot) => {
                slot.seq = seq;
                slot.frame = slot.frame.max(frame);
                true
            }
            None => false,
        }
    }

    /// Drop every queued job whose last paint frame is older than `min_frame`.
    pub fn prune_before(&self, min_frame: u64) -> Vec<K> {
        let mut st = self.lock();
        let stale: Vec<K> = st
            .items
            .iter()
            .filter(|(_, s)| s.frame < min_frame)
            .map(|(k, _)| k.clone())
            .collect();
        for k in &stale {
            st.items.remove(k);
        }
        stale
    }

    /// Start a new generation: everything queued is dropped immediately and jobs that are
    /// already being decoded become stale. Returns the new generation id.
    pub fn cancel_all(&self) -> u64 {
        let mut st = self.lock();
        st.gen_id += 1;
        st.items.clear();
        st.gen_id
    }

    pub fn generation(&self) -> u64 {
        self.lock().gen_id
    }

    #[cfg(test)]
    pub fn is_current(&self, gen_id: u64) -> bool {
        self.lock().gen_id == gen_id
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }

    /// Wake all workers and make [`ThumbQueue::pop_blocking`] return `None` from now on.
    pub fn close(&self) {
        let mut st = self.lock();
        st.closed = true;
        st.items.clear();
        drop(st);
        self.ready.notify_all();
    }

    fn take_newest(st: &mut State<K, T>) -> Option<ThumbJob<K, T>> {
        let key = st.items.iter().max_by_key(|(_, s)| s.seq).map(|(k, _)| k.clone())?;
        let slot = st.items.remove(&key)?;
        Some(ThumbJob {
            gen_id: st.gen_id,
            key,
            payload: slot.payload,
        })
    }

    /// Pop the highest-priority (most recently requested) job without waiting.
    #[cfg(test)]
    pub fn try_pop(&self) -> Option<ThumbJob<K, T>> {
        let mut st = self.lock();
        if st.closed {
            return None;
        }
        Self::take_newest(&mut st)
    }

    /// Block until a job is available; `None` once the queue is closed.
    pub fn pop_blocking(&self) -> Option<ThumbJob<K, T>> {
        let mut st = self.lock();
        loop {
            if st.closed {
                return None;
            }
            if let Some(job) = Self::take_newest(&mut st) {
                return Some(job);
            }
            st = self.ready.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    fn drain(q: &ThumbQueue<u32, ()>) -> Vec<u32> {
        std::iter::from_fn(|| q.try_pop().map(|j| j.key)).collect()
    }

    #[test]
    fn newest_request_decodes_first() {
        let q = ThumbQueue::new(64);
        for k in 0..5u32 {
            q.push(k, (), 1);
        }
        assert_eq!(drain(&q), vec![4, 3, 2, 1, 0]);
    }

    #[test]
    fn repainted_pending_cell_jumps_to_front() {
        let q = ThumbQueue::new(64);
        for k in 0..4u32 {
            q.push(k, (), 1);
        }
        assert!(q.touch(&0, 2));
        assert!(!q.touch(&99, 2));
        // Re-pushing an existing key also re-prioritises it without duplicating it.
        q.push(1, (), 2);
        assert_eq!(q.len(), 4);
        assert_eq!(drain(&q), vec![1, 0, 3, 2]);
    }

    #[test]
    fn cancel_drops_queue_and_invalidates_in_flight_jobs() {
        let q = ThumbQueue::new(64);
        for k in 0..300u32 {
            q.push(k, (), 1);
        }
        let in_flight = q.try_pop().expect("job");
        assert!(q.is_current(in_flight.gen_id));
        let new_gen = q.cancel_all();
        assert_eq!(q.len(), 0, "stale folder requests must be gone at once");
        assert!(!q.is_current(in_flight.gen_id));
        assert_eq!(q.generation(), new_gen);
        q.push(7, (), 2);
        let job = q.try_pop().expect("new job");
        assert_eq!(job.key, 7);
        assert_eq!(job.gen_id, new_gen);
    }

    #[test]
    fn cap_evicts_oldest_offscreen_requests() {
        let q = ThumbQueue::new(3);
        let mut evicted = Vec::new();
        for k in 0..6u32 {
            evicted.extend(q.push(k, (), 1));
        }
        evicted.sort_unstable();
        assert_eq!(evicted, vec![0, 1, 2]);
        assert_eq!(drain(&q), vec![5, 4, 3]);
    }

    #[test]
    fn prune_drops_cells_scrolled_out_of_view() {
        let q = ThumbQueue::new(4096);
        // Frame 1: the top of a 2,000-picture folder was visible.
        for k in 0..60u32 {
            q.push(k, (), 1);
        }
        // Frame 2: user dragged the scrollbar to the middle; cell 10 is still on screen.
        for k in 1000..1060u32 {
            q.push(k, (), 2);
        }
        q.touch(&10, 2);
        let mut pruned = q.prune_before(2);
        pruned.sort_unstable();
        assert_eq!(pruned.len(), 59);
        assert!(!pruned.contains(&10));
        let order = drain(&q);
        assert_eq!(order.len(), 61);
        assert_eq!(order[0], 10, "most recently painted cell first");
        assert_eq!(order[1], 1059);
        assert!(order.iter().all(|k| *k == 10 || *k >= 1000));
    }

    #[test]
    fn close_wakes_blocked_workers() {
        let q: Arc<ThumbQueue<u32, ()>> = Arc::new(ThumbQueue::new(8));
        let qw = Arc::clone(&q);
        let h = thread::spawn(move || qw.pop_blocking().map(|j| j.key));
        thread::sleep(Duration::from_millis(20));
        q.close();
        assert_eq!(h.join().expect("worker"), None);
        q.push(1, (), 1);
        assert!(q.try_pop().is_none());
    }

    #[test]
    fn blocked_worker_receives_pushed_job() {
        let q: Arc<ThumbQueue<u32, ()>> = Arc::new(ThumbQueue::new(8));
        let qw = Arc::clone(&q);
        let h = thread::spawn(move || qw.pop_blocking().map(|j| j.key));
        thread::sleep(Duration::from_millis(10));
        q.push(42, (), 1);
        assert_eq!(h.join().expect("worker"), Some(42));
    }
}
