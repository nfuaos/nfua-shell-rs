//! Compact sorted token -> entry-ID inverted index.
//!
//! Memory layout (no per-token heap allocation in the steady state):
//! - `tok_text`: every distinct token concatenated once, in sorted order;
//! - `tok_off` / `post_off`: one `u32` start offset per token (+1 sentinel), so a token costs
//!   8 bytes of bookkeeping plus its UTF-8 bytes;
//! - `post`: all posting lists as LEB128 varint gaps of strictly ascending entry IDs
//!   (~1-3 bytes per ID instead of 4).
//!
//! Live inserts (inotify upserts) go to a small `delta` `BTreeMap` that is merged into the frozen
//! base once it grows past [`DELTA_COMPACT_TOKENS`]. Bulk builds (full crawl, snapshot load,
//! subtree rescan) use a transient hash vocabulary + flat `(token, id)` pair list and are frozen
//! with a stable counting sort, so the build peak never holds one `String` + `Vec` per token.

use std::collections::btree_map;
use std::collections::{BTreeMap, HashMap};
use std::iter::Peekable;
use std::ops::Bound;

/// Merge the live delta into the frozen base once it holds this many distinct tokens.
pub const DELTA_COMPACT_TOKENS: usize = 4096;

struct Bulk {
    vocab: HashMap<Box<str>, u32>,
    /// Per bulk token: IDs already held in the base (for caps) + IDs added in this bulk pass.
    base_cnt: Vec<u32>,
    cnt: Vec<u32>,
    last: Vec<u32>,
    pairs: Vec<(u32, u32)>,
    new_tokens: usize,
}

#[derive(Default)]
pub struct TokenIndex {
    tok_text: String,
    tok_off: Vec<u32>,
    post_off: Vec<u32>,
    post: Vec<u8>,
    delta: BTreeMap<Box<str>, Vec<u32>>,
    /// Tokens in `delta` that are not also in the base (keeps `len()` O(1)).
    delta_new: usize,
    /// IDs held across all `delta` lists (keeps [`fast_heap_bytes`](Self::fast_heap_bytes) O(1)).
    delta_ids: usize,
    bulk: Option<Bulk>,
    max_ids: usize,
    max_vocab: usize,
}

impl std::fmt::Debug for TokenIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenIndex")
            .field("tokens", &self.len())
            .field("heap_bytes", &self.heap_bytes())
            .finish()
    }
}

/// A posting list view: frozen varint part followed by live delta IDs (both ascending).
#[derive(Clone, Copy)]
pub struct Postings<'a> {
    packed: &'a [u8],
    live: &'a [u32],
}

impl<'a> Postings<'a> {
    /// Number of IDs (each varint ends with exactly one byte below `0x80`).
    pub fn len(&self) -> usize {
        self.packed.iter().filter(|&&b| b < 0x80).count() + self.live.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.packed.is_empty() && self.live.is_empty()
    }

    pub fn iter(&self) -> PostingsIter<'a> {
        PostingsIter {
            packed: self.packed,
            pos: 0,
            prev: 0,
            live: self.live.iter(),
        }
    }
}

pub struct PostingsIter<'a> {
    packed: &'a [u8],
    pos: usize,
    prev: u32,
    live: std::slice::Iter<'a, u32>,
}

impl Iterator for PostingsIter<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        if self.pos < self.packed.len() {
            let mut val: u32 = 0;
            let mut shift = 0u32;
            while let Some(&b) = self.packed.get(self.pos) {
                self.pos += 1;
                if shift < 32 {
                    val |= u32::from(b & 0x7f) << shift;
                }
                shift += 7;
                if b < 0x80 {
                    break;
                }
            }
            self.prev = self.prev.wrapping_add(val);
            return Some(self.prev);
        }
        self.live.next().copied()
    }
}

fn push_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// Sorted merge of the frozen base and the live delta, starting at the first token `>= from`.
pub struct TokIter<'a> {
    ti: &'a TokenIndex,
    i: usize,
    delta: Peekable<btree_map::Range<'a, Box<str>, Vec<u32>>>,
}

impl<'a> Iterator for TokIter<'a> {
    type Item = (&'a str, Postings<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        let ti = self.ti;
        let base = (self.i < ti.base_len()).then(|| ti.base_tok(self.i));
        let delta_tok = self.delta.peek().map(|&(k, _)| &**k);
        match (base, delta_tok) {
            (None, None) => None,
            (Some(b), d) if d.map(|d| b < d).unwrap_or(true) => {
                let p = Postings {
                    packed: ti.base_post(self.i),
                    live: &[],
                };
                self.i += 1;
                Some((b, p))
            }
            (Some(b), Some(d)) if b == d => {
                let packed = ti.base_post(self.i);
                self.i += 1;
                let (_, v) = self.delta.next()?;
                Some((b, Postings { packed, live: v }))
            }
            _ => {
                let (k, v) = self.delta.next()?;
                Some((
                    &**k,
                    Postings {
                        packed: &[],
                        live: v,
                    },
                ))
            }
        }
    }
}

impl TokenIndex {
    /// `max_vocab` / `max_ids` cap the number of distinct tokens / IDs per token
    /// (`usize::MAX` = unbounded).
    pub fn with_caps(max_vocab: usize, max_ids: usize) -> Self {
        Self {
            max_ids,
            max_vocab,
            ..Self::default()
        }
    }

    #[inline]
    fn base_len(&self) -> usize {
        self.tok_off.len().saturating_sub(1)
    }

    #[inline]
    fn base_tok(&self, i: usize) -> &str {
        let a = self.tok_off[i] as usize;
        let b = self.tok_off[i + 1] as usize;
        self.tok_text.get(a..b).unwrap_or("")
    }

    #[inline]
    fn base_post(&self, i: usize) -> &[u8] {
        let a = self.post_off[i] as usize;
        let b = self.post_off[i + 1] as usize;
        self.post.get(a..b).unwrap_or(&[])
    }

    /// First base index whose token is `>= key`.
    fn base_lower_bound(&self, key: &str) -> usize {
        let (mut lo, mut hi) = (0usize, self.base_len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.base_tok(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn base_find(&self, key: &str) -> Option<usize> {
        let i = self.base_lower_bound(key);
        (i < self.base_len() && self.base_tok(i) == key).then_some(i)
    }

    /// Number of distinct tokens.
    pub fn len(&self) -> usize {
        self.base_len()
            + self.delta_new
            + self.bulk.as_ref().map(|b| b.new_tokens).unwrap_or(0)
    }

    /// Sorted (token, postings) iteration starting at the first token `>= from`.
    pub fn iter_from<'a>(&'a self, from: &str) -> TokIter<'a> {
        TokIter {
            ti: self,
            i: self.base_lower_bound(from),
            delta: self
                .delta
                .range::<str, _>((Bound::Included(from), Bound::Unbounded))
                .peekable(),
        }
    }

    /// Iterate all tokens starting with `prefix` in sorted order.
    pub fn prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (&'a str, Postings<'a>)> {
        self.iter_from(prefix)
            .take_while(move |(t, _)| t.starts_with(prefix))
    }

    #[cfg(test)]
    pub fn get(&self, tok: &str) -> Postings<'_> {
        let packed = self.base_find(tok).map(|i| self.base_post(i)).unwrap_or(&[]);
        let live = self.delta.get(tok).map(Vec::as_slice).unwrap_or(&[]);
        Postings { packed, live }
    }

    /// Switch to bulk mode: following [`push`](Self::push) calls go to a flat pair list until
    /// [`finish_bulk`](Self::finish_bulk). Any pending live delta is merged first.
    pub fn begin_bulk(&mut self) {
        if self.bulk.is_some() {
            return;
        }
        if !self.delta.is_empty() {
            self.compact(|_| true);
        }
        self.bulk = Some(Bulk {
            vocab: HashMap::new(),
            base_cnt: Vec::new(),
            cnt: Vec::new(),
            last: Vec::new(),
            pairs: Vec::new(),
            new_tokens: 0,
        });
    }

    /// Freeze everything collected in bulk mode into the compact base.
    pub fn finish_bulk(&mut self, alive: impl Fn(u32) -> bool) {
        if self.bulk.is_some() {
            self.compact(alive);
        }
    }

    /// Add `eid` to `tok`'s posting list (respecting caps; consecutive duplicates ignored).
    pub fn push(&mut self, tok: &str, eid: u32) {
        if tok.is_empty() {
            return;
        }
        if self.bulk.is_some() {
            self.push_bulk(tok, eid);
            return;
        }
        // Fresh entry IDs are always larger than anything frozen, so only the per-token count
        // (for capped indexes) has to be read from the base; duplicates are dropped at compaction.
        let base_i = self.base_find(tok);
        let base_n = match base_i {
            Some(i) if self.max_ids != usize::MAX => Postings {
                packed: self.base_post(i),
                live: &[],
            }
            .len(),
            _ => 0,
        };
        let max_ids = self.max_ids;
        if let Some(list) = self.delta.get_mut(tok) {
            if base_n + list.len() < max_ids && list.last().copied() != Some(eid) {
                list.push(eid);
                self.delta_ids += 1;
            }
            return;
        }
        if base_i.is_some() {
            if base_n < max_ids {
                self.delta.insert(tok.into(), vec![eid]);
                self.delta_ids += 1;
            }
            return;
        }
        if self.len() < self.max_vocab {
            self.delta.insert(tok.into(), vec![eid]);
            self.delta_new += 1;
            self.delta_ids += 1;
        }
    }

    fn push_bulk(&mut self, tok: &str, eid: u32) {
        let in_vocab = self.bulk.as_ref().and_then(|b| b.vocab.get(tok).copied());
        let tid = match in_vocab {
            Some(t) => t,
            None => {
                let base_i = self.base_find(tok);
                if base_i.is_none() && self.len() >= self.max_vocab {
                    return;
                }
                let base_n = match base_i {
                    Some(i) if self.max_ids != usize::MAX => Postings {
                        packed: self.base_post(i),
                        live: &[],
                    }
                    .len() as u32,
                    _ => 0,
                };
                let Some(b) = self.bulk.as_mut() else { return };
                let t = b.cnt.len() as u32;
                b.vocab.insert(tok.into(), t);
                b.base_cnt.push(base_n);
                b.cnt.push(0);
                b.last.push(0);
                if base_i.is_none() {
                    b.new_tokens += 1;
                }
                t
            }
        };
        let max_ids = self.max_ids;
        let Some(b) = self.bulk.as_mut() else { return };
        let ti = tid as usize;
        if (b.base_cnt[ti] + b.cnt[ti]) as usize >= max_ids || b.last[ti] == eid {
            return;
        }
        b.cnt[ti] += 1;
        b.last[ti] = eid;
        b.pairs.push((tid, eid));
    }

    /// Merge the live delta once it has grown large (keeps inserts and lookups cheap).
    pub fn maybe_compact(&mut self, alive: impl Fn(u32) -> bool) {
        if self.bulk.is_none() && self.delta.len() >= DELTA_COMPACT_TOKENS {
            self.compact(alive);
        }
    }

    /// Rebuild the frozen base from base + delta + bulk, dropping IDs for which `alive` is false
    /// and tokens left with no IDs.
    pub fn compact(&mut self, alive: impl Fn(u32) -> bool) {
        // 1. Freeze the bulk part: sort its vocabulary, then a stable counting sort of the pairs.
        let mut bulk_toks: Vec<(Box<str>, u32)> = Vec::new();
        let mut bulk_start: Vec<u32> = Vec::new();
        let mut bulk_ids: Vec<u32> = Vec::new();
        if let Some(b) = self.bulk.take() {
            let Bulk {
                vocab, cnt, pairs, ..
            } = b;
            bulk_toks = vocab.into_iter().collect();
            bulk_toks.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            // `start[tid]` = first slot of token `tid` in `bulk_ids` (in sorted token order).
            let mut start = vec![0u32; cnt.len()];
            let mut acc = 0u32;
            for (_, tid) in &bulk_toks {
                start[*tid as usize] = acc;
                acc += cnt[*tid as usize];
            }
            bulk_start = bulk_toks.iter().map(|(_, t)| start[*t as usize]).collect();
            bulk_start.push(acc);
            let mut cursor = start;
            drop(cnt);
            bulk_ids = vec![0u32; acc as usize];
            for (tid, eid) in pairs {
                let c = &mut cursor[tid as usize];
                bulk_ids[*c as usize] = eid;
                *c += 1;
            }
        }

        // 2. Three-way sorted merge into new compact arrays.
        let old_text = std::mem::take(&mut self.tok_text);
        let old_tok_off = std::mem::take(&mut self.tok_off);
        let old_post_off = std::mem::take(&mut self.post_off);
        let old_post = std::mem::take(&mut self.post);
        let delta = std::mem::take(&mut self.delta);
        self.delta_new = 0;
        self.delta_ids = 0;
        let old_n = old_tok_off.len().saturating_sub(1);
        let old_tok = |i: usize| -> &str {
            old_text
                .get(old_tok_off[i] as usize..old_tok_off[i + 1] as usize)
                .unwrap_or("")
        };
        let old_ids = |i: usize| Postings {
            packed: old_post
                .get(old_post_off[i] as usize..old_post_off[i + 1] as usize)
                .unwrap_or(&[]),
            live: &[],
        };

        let est_toks = old_n + delta.len() + bulk_toks.len();
        let mut text = String::with_capacity(
            old_text.len()
                + delta.keys().map(|k| k.len()).sum::<usize>()
                + bulk_toks.iter().map(|(k, _)| k.len()).sum::<usize>(),
        );
        let mut tok_off: Vec<u32> = Vec::with_capacity(est_toks + 1);
        let mut post_off: Vec<u32> = Vec::with_capacity(est_toks + 1);
        let delta_ids: usize = delta.values().map(Vec::len).sum();
        let mut post: Vec<u8> =
            Vec::with_capacity(old_post.len() + (delta_ids + bulk_ids.len()) * 2);

        let mut scratch: Vec<u32> = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);
        let mut d = delta.iter().peekable();
        loop {
            let a = (i < old_n).then(|| old_tok(i));
            let dk = d.peek().map(|&(k, _)| &**k);
            let c = (j < bulk_toks.len()).then(|| &*bulk_toks[j].0);
            let Some(min) = [a, dk, c].into_iter().flatten().min() else {
                break;
            };
            scratch.clear();
            if a == Some(min) {
                scratch.extend(old_ids(i).iter());
                i += 1;
            }
            if dk == Some(min) {
                if let Some((_, v)) = d.next() {
                    scratch.extend_from_slice(v);
                }
            }
            if c == Some(min) {
                let s = bulk_start[j] as usize;
                let e = bulk_start[j + 1] as usize;
                scratch.extend_from_slice(&bulk_ids[s..e]);
                j += 1;
            }
            scratch.retain(|&id| id != 0 && alive(id));
            if !scratch.windows(2).all(|w| w[0] < w[1]) {
                scratch.sort_unstable();
                scratch.dedup();
            }
            if scratch.is_empty() {
                continue;
            }
            tok_off.push(text.len() as u32);
            post_off.push(post.len() as u32);
            text.push_str(min);
            let mut prev = 0u32;
            for &id in &scratch {
                push_varint(&mut post, id - prev);
                prev = id;
            }
        }
        if !tok_off.is_empty() {
            tok_off.push(text.len() as u32);
            post_off.push(post.len() as u32);
        }
        text.shrink_to_fit();
        tok_off.shrink_to_fit();
        post_off.shrink_to_fit();
        post.shrink_to_fit();
        self.tok_text = text;
        self.tok_off = tok_off;
        self.post_off = post_off;
        self.post = post;
    }

    pub fn shrink_to_fit(&mut self) {
        self.tok_text.shrink_to_fit();
        self.tok_off.shrink_to_fit();
        self.post_off.shrink_to_fit();
        self.post.shrink_to_fit();
        for v in self.delta.values_mut() {
            v.shrink_to_fit();
        }
    }

    /// O(1) heap estimate for budget checks on every insert (no walk over the vocabulary).
    pub fn fast_heap_bytes(&self) -> usize {
        let base = self.tok_text.capacity()
            + (self.tok_off.capacity() + self.post_off.capacity()) * 4
            + self.post.capacity();
        // Per delta token: B-tree slot + boxed key + Vec header (~80 bytes), plus 4 per ID.
        let delta = self.delta.len() * 80 + self.delta_ids * 4;
        let bulk = self
            .bulk
            .as_ref()
            .map(|b| {
                // Hash slot + boxed key (~40 bytes per token, keys average well below 16 bytes).
                b.vocab.capacity() * 40
                    + (b.base_cnt.capacity() + b.cnt.capacity() + b.last.capacity()) * 4
                    + b.pairs.capacity() * 8
            })
            .unwrap_or(0);
        base + delta + bulk
    }

    /// Heap bytes held (array capacities + an estimate for the small live delta).
    pub fn heap_bytes(&self) -> usize {
        let base = self.tok_text.capacity()
            + (self.tok_off.capacity() + self.post_off.capacity()) * 4
            + self.post.capacity();
        let delta: usize = self
            .delta
            .iter()
            .map(|(k, v)| k.len() + v.capacity() * 4 + 64)
            .sum();
        let bulk = self
            .bulk
            .as_ref()
            .map(|b| {
                b.vocab.capacity() * 24
                    + b.vocab.keys().map(|k| k.len()).sum::<usize>()
                    + (b.base_cnt.capacity() + b.cnt.capacity() + b.last.capacity()) * 4
                    + b.pairs.capacity() * 8
            })
            .unwrap_or(0);
        base + delta + bulk
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(p: Postings<'_>) -> Vec<u32> {
        p.iter().collect()
    }

    #[test]
    fn test_live_bulk_compact_and_merged_prefix_iteration() {
        let mut t = TokenIndex::with_caps(usize::MAX, usize::MAX);
        t.begin_bulk();
        t.push("photo", 1);
        t.push("holiday", 1);
        t.push("photo", 2);
        t.push("photo", 2); // consecutive duplicate ignored
        t.push("photos", 300_000);
        t.finish_bulk(|_| true);
        assert_eq!(t.len(), 3);
        assert_eq!(ids(t.get("photo")), vec![1, 2]);
        assert_eq!(t.get("photo").len(), 2);

        // Live delta merges into the same sorted view.
        t.push("photo", 400_000);
        t.push("phone", 400_001);
        assert_eq!(t.len(), 4);
        assert_eq!(ids(t.get("photo")), vec![1, 2, 400_000]);
        let toks: Vec<&str> = t.prefix("ph").map(|(k, _)| k).collect();
        assert_eq!(toks, vec!["phone", "photo", "photos"]);
        let all: Vec<&str> = t.iter_from("").map(|(k, _)| k).collect();
        assert_eq!(all, vec!["holiday", "phone", "photo", "photos"]);

        // Compaction drops dead IDs and empty tokens.
        t.compact(|eid| eid != 1 && eid != 400_001);
        assert_eq!(t.len(), 2); // photo + photos
        assert_eq!(ids(t.get("photo")), vec![2, 400_000]);
        assert!(t.get("holiday").is_empty());
        assert!(t.get("phone").is_empty());
    }

    #[test]
    fn test_caps_hold_across_base_delta_and_bulk() {
        let mut t = TokenIndex::with_caps(2, 3);
        t.begin_bulk();
        for eid in 1..=10 {
            t.push("alpha", eid);
        }
        t.push("beta", 1);
        t.push("gamma", 1); // vocab full
        t.finish_bulk(|_| true);
        assert_eq!(ids(t.get("alpha")), vec![1, 2, 3]);
        assert!(t.get("gamma").is_empty());
        t.push("beta", 20);
        t.push("beta", 21);
        t.push("beta", 22); // cap 3 reached (1, 20, 21)
        t.push("delta", 23); // vocab full
        assert_eq!(ids(t.get("beta")), vec![1, 20, 21]);
        assert_eq!(t.len(), 2);
        t.begin_bulk();
        t.push("beta", 30);
        t.finish_bulk(|_| true);
        assert_eq!(ids(t.get("beta")), vec![1, 20, 21]);
    }
}
