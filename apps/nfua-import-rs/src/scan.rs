//! Local and GVfs media tree scanner matching `nfua_import/scan.py`.

use crate::devices::Device;
use crate::gioio::{self, GioError};
use crate::media::{self, ScannedFile};
use crate::safety;
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_DEPTH: usize = 14;

#[derive(Debug)]
pub enum ScanError {
    Cancelled,
    Gio(GioError),
}

fn safe_rel(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.iter().any(|&p| p.is_empty() || p == "." || p == "..") {
        return None;
    }
    Some(parts.join("/"))
}

pub fn walk_local<F>(root: &Path, mut progress: Option<F>) -> Result<Vec<ScannedFile>, ScanError>
where
    F: FnMut(usize, &str) -> bool,
{
    let root = safety::resolve_realpath(root);
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.clone(), String::new(), 0)];

    while let Some((cur, rel_dir, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        let mut entries: Vec<(String, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut subdirs = Vec::new();
        for (name, p) in entries {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                if !media::skip_dir(&name) && depth < MAX_DEPTH {
                    let sub_rel = if rel_dir.is_empty() {
                        name
                    } else {
                        format!("{rel_dir}/{name}")
                    };
                    subdirs.push((p, sub_rel, depth + 1));
                }
                continue;
            }
            if !meta.file_type().is_file() {
                continue;
            }
            if media::file_kind(&name).is_none() {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            let mtime = Some(meta.mtime() as f64 + (meta.mtime_nsec() as f64) * 1e-9);
            let (t, src) = media::local_time(&p, &name);
            let uri = format!("file://{}", gioio::percent_encode_path(&p.to_string_lossy()));
            out.push(ScannedFile {
                rel,
                name,
                size: meta.len(),
                mtime,
                uri,
                path: Some(p),
                time: t,
                time_src: src.map(String::from),
            });
        }

        if let Some(ref mut cb) = progress {
            let where_str = if rel_dir.is_empty() { "." } else { &rel_dir };
            if !cb(out.len(), where_str) {
                return Err(ScanError::Cancelled);
            }
        }

        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    Ok(out)
}

pub fn walk_gio<F>(
    root_in: &str,
    mut progress: Option<F>,
    only: Option<&[String]>,
) -> Result<Vec<ScannedFile>, ScanError>
where
    F: FnMut(usize, &str) -> bool,
{
    let root = format!("{}/", root_in.trim_end_matches('/'));
    let mut out = Vec::new();
    let mut todo: VecDeque<(String, usize)> = VecDeque::new();
    if let Some(dirs) = only {
        for d in dirs {
            todo.push_back((format!("{}/", gioio::child(&root, d)), 1));
        }
    } else {
        todo.push_back((root.clone(), 0));
    }

    while let Some((uri, depth)) = todo.pop_front() {
        let entries = gioio::list_dir(&uri).map_err(ScanError::Gio)?;
        for e in entries {
            let Ok(name) = gioio::safe_name(&e.name) else {
                continue;
            };
            let raw_rel = if let Some(rest) = e.uri.strip_prefix(&root) {
                let dec = gioio::percent_decode(rest);
                if e.is_dir {
                    dec.trim_end_matches('/').to_string()
                } else {
                    dec
                }
            } else {
                name.clone()
            };
            let Some(rel) = safe_rel(&raw_rel) else {
                continue;
            };
            if e.is_dir {
                if !media::skip_dir(&name) && depth < MAX_DEPTH {
                    todo.push_back((e.uri, depth + 1));
                }
                continue;
            }
            if media::file_kind(&name).is_none() {
                continue;
            }
            out.push(ScannedFile {
                rel,
                name,
                size: e.size,
                mtime: e.mtime,
                uri: e.uri,
                path: None,
                time: None,
                time_src: None,
            });
        }
        if let Some(ref mut cb) = progress {
            let where_str = match uri.strip_prefix(&root) {
                Some(rest) => gioio::percent_decode(rest),
                None => uri.clone(),
            };
            if !cb(out.len(), &where_str) {
                return Err(ScanError::Cancelled);
            }
        }
    }

    Ok(out)
}

pub fn scan<F>(dev: &Device, progress: Option<F>) -> Result<Vec<ScannedFile>, ScanError>
where
    F: FnMut(usize, &str) -> bool,
{
    if let Some(ref p) = dev.path {
        return walk_local(p, progress);
    }
    let default_only = vec!["DCIM".to_string()];
    let only = if let Some(ref s) = dev.scan_only {
        Some(s.as_slice())
    } else if dev.kind == "iphone" {
        Some(default_only.as_slice())
    } else {
        None
    };
    let root = if !dev.uri.is_empty() {
        &dev.uri
    } else {
        &dev.activation_root
    };
    walk_gio(root, progress, only)
}
