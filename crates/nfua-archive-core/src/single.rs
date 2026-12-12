//! Single compressed files: `notes.txt.zst` holds `notes.txt`.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::budget::{Limits, RatioWatch};
use crate::codec::{self, Codec, EncodeOptions};
use crate::job::{Answer, ArchiveId, Ask};
use crate::sink::SafeTree;
use crate::{JobControl, Progress, Result};

/// Name of the file inside: the archive's name without its compression extension.
pub fn member_name(archive: &Path) -> String {
    let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    for ext in [".gz", ".zst", ".xz", ".bz2", ".gzip", ".zstd", ".z"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return name[..name.len() - ext.len()].to_string();
        }
    }
    format!("{name}.out")
}

/// Counts the compressed bytes the decoder has taken.
struct Counted {
    inner: File,
    n: Arc<AtomicU64>,
}

impl Read for Counted {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n.fetch_add(k as u64, Ordering::Relaxed);
        Ok(k)
    }
}

/// The decoded stream, watched: over the limits it asks once, and stops on "abort".
struct Watched<'a, R> {
    inner: R,
    consumed: Arc<AtomicU64>,
    out: u64,
    watch: Option<RatioWatch>,
    ask: &'a mut dyn FnMut(Ask) -> Answer,
    id: ArchiveId,
}

impl<R: Read> Read for Watched<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.out = self.out.saturating_add(n as u64);
        if let Some(w) = &mut self.watch {
            if w.over(self.out, self.consumed.load(Ordering::Relaxed)) {
                let consumed = self.consumed.load(Ordering::Relaxed);
                match (self.ask)(Ask::Ratio { written: self.out, consumed, id: self.id }) {
                    // Confirmed once: the rest is bounded by the free space only.
                    Answer::Continue => self.watch = None,
                    _ => return Err(crate::cancelled_io()),
                }
            }
        }
        Ok(n)
    }
}

/// Decompress into `tree`. The size is unknown up front: the tree's total cap (the free space)
/// bounds the output, and `limits` decide when the user is asked whether to go on.
pub fn extract(
    archive: &Path,
    codec: Codec,
    tree: &mut SafeTree,
    limits: &Limits,
    id: ArchiveId,
    ctl: &JobControl,
    ask: &mut dyn FnMut(Ask) -> Answer,
) -> Result<u64> {
    let f = crate::open_regular(archive)?;
    let meta = f.metadata()?;
    let mtime = std::os::unix::fs::MetadataExt::mtime(&meta);
    let consumed = Arc::new(AtomicU64::new(0));
    let dec = codec::decoder(codec, Box::new(Counted { inner: f, n: Arc::clone(&consumed) }))?;
    let mut w = Watched { inner: dec, consumed, out: 0, watch: Some(RatioWatch::for_limits(limits)), ask, id };
    let name = member_name(archive);
    tree.write_file(&name, &mut w, None, Some(0o644), mtime, ctl)
}

/// Compress `src` into `out`.
pub fn compress(src: &Path, out: &mut (dyn std::io::Write + Send), codec: Codec, opts: EncodeOptions, ctl: &JobControl) -> Result<()> {
    let mut input = Progress { inner: crate::open_regular(src)?, ctl };
    let mut enc = codec::encoder(codec, Box::new(out), opts)?;
    std::io::copy(&mut input, &mut enc)?;
    enc.finish()?;
    Ok(())
}

/// Read all of a single compressed file, checking its integrity; returns the size.
pub fn test(archive: &Path, codec: Codec, ctl: &JobControl) -> Result<u64> {
    let dec = codec::decoder(codec, Box::new(crate::open_regular(archive)?))?;
    let mut p = Progress { inner: dec, ctl };
    let n = std::io::copy(&mut p, &mut std::io::sink()).map_err(|e| {
        if crate::is_cancel(&e) {
            crate::Error::Cancelled
        } else if e.kind() == std::io::ErrorKind::InvalidData {
            crate::Error::Damaged(e.to_string())
        } else {
            e.into()
        }
    })?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn member_names() {
        assert_eq!(member_name(&PathBuf::from("/x/notes.txt.zst")), "notes.txt");
        assert_eq!(member_name(&PathBuf::from("a.TXT.GZ")), "a.TXT");
        assert_eq!(member_name(&PathBuf::from(".gz")), ".gz.out");
        assert_eq!(member_name(&PathBuf::from("blob")), "blob.out");
    }
}
