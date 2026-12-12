//! The real kernel side: load, pin, stage, switch and detach.
//!
//! Layout below `/sys/fs/bpf/nfua-fw/` (mode 0700, root):
//! `maps/<map>`, `prog/<program>` and `links/<hook>`. Links are attached to the root cgroup, so
//! they apply to every process in every network namespace, and they stay after the helper exits.
//!
//! A ruleset change never leaves a moment without enforcement, and a failure at any step leaves
//! the running ruleset as it was:
//! 1. `stage`: wait until no program still reads the inactive half, fill it, write its settings,
//!    attach the hooks the new ruleset adds (they read the old half until the switch).
//! 2. `commit`: pin those links, record the new state, then publish the new half with one 64-bit
//!    store into `fw_live`, wait for readers of the old word to finish, and only then detach hooks
//!    the new ruleset no longer needs.
//!
//! A new build of the object is pinned whole into `nfua-fw-next/` first; after its word is
//! published the two folders swap in one `rename(RENAME_EXCHANGE)` and the old build is removed.

use super::abi::{self, FwApp, FwCfg, FwEvent, FwHit, FwIdent, FwIterRec, FwRules};
use super::{Compiled, Guard, Hook, KernelStatus};
use crate::hash::sha256_hex;
use nfua_bpf::sys::{self, Map, MmapU64s};
use nfua_bpf::{Libbpf, RingBuffer};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const MAPS: &[&str] = &[
    "fw_live", "fw_cfg", "fw_sync", "fw_sync_inner", "fw_apps_a", "fw_apps_b", "fw_rules_a", "fw_rules_b", "fw_cg_a",
    "fw_cg_b", "fw_uid_a", "fw_uid_b", "fw_sk", "fw_stamp", "fw_events", "fw_stats", "fw_hits",
];
const ITER_PROG: &str = "fw_ident_iter";
const EXE_ITER_PROG: &str = "fw_exe_iter";
const STAT_NAMES: [&str; 6] = ["deny_create", "deny_connect", "deny_sendmsg", "events_dropped", "ident_fail", "stamps"];
/// Runtime bits a live view sets; never part of a ruleset.
const RT_BITS: u64 = (abi::FWC_MONITOR | abi::FWC_ATTRIB) as u64;

/// `appguard/kernel.json`: what is pinned now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Pinned {
    object: String,
    generation: u64,
    hooks: BTreeSet<Hook>,
    mode: u32,
    flags: u32,
    /// `FW_STAMP_ABI` of the pinned object (exec stamps move to a new build only when equal).
    stamp_abi: u32,
}

/// Open handles of one object: either the pinned one or a freshly loaded one.
struct Handles {
    maps: BTreeMap<&'static str, Map>,
    progs: BTreeMap<&'static str, OwnedFd>,
    live: MmapU64s,
    /// Not pinned yet (first load, or a new build replacing the pinned one).
    fresh: bool,
}

impl Handles {
    fn map(&self, name: &str) -> Result<&Map, String> {
        self.maps.get(name).ok_or_else(|| format!("map {name} is missing"))
    }

    fn prog(&self, name: &str) -> Result<std::os::fd::BorrowedFd<'_>, String> {
        self.progs.get(name).map(|f| f.as_fd()).ok_or_else(|| format!("program {name} is missing"))
    }

    fn slot(&self, i: u32) -> &AtomicU64 {
        // fw_live has FW_LIVE_SLOTS entries; checked when the handles were made.
        self.live.get(i as usize).expect("fw_live slot")
    }

    /// The published word (`generation << 1 | half`, 0 = nothing).
    fn word(&self) -> u64 {
        self.slot(abi::FW_LIVE_WORD).load(Ordering::SeqCst)
    }

    fn rt(&self) -> &AtomicU64 {
        self.slot(abi::FW_LIVE_RT)
    }

    fn publish(&self, word: u64) {
        self.slot(abi::FW_LIVE_WORD).store(word, Ordering::SeqCst);
    }

    /// Return only once no program can still be running with a word read before this call
    /// (updating a map-in-map element waits for an RCU grace period).
    fn sync(&self) -> Result<(), String> {
        let inner = self.map("fw_sync_inner")?.as_fd().as_raw_fd() as u32;
        self.map("fw_sync")?
            .update(&0u32.to_ne_bytes(), &inner.to_ne_bytes(), sys::BPF_ANY)
            .map_err(|e| io(e, "fw_sync"))
    }

    fn cfg(&self, half: u32) -> Result<FwCfg, String> {
        let m = self.map("fw_cfg")?;
        let mut v = vec![0u8; m.value_len()];
        m.lookup(&half.to_ne_bytes(), &mut v).map_err(|e| io(e, "fw_cfg"))?;
        Ok(abi::read::<FwCfg>(&v).unwrap_or_default())
    }

    fn write_cfg(&self, half: u32, cfg: &FwCfg) -> Result<(), String> {
        self.map("fw_cfg")?.update(&half.to_ne_bytes(), abi::bytes(cfg), sys::BPF_ANY).map_err(|e| io(e, "fw_cfg"))
    }

    fn sum_percpu_u64(&self, map: &str, key: u32) -> u64 {
        let Ok(m) = self.map(map) else { return 0 };
        let mut v = vec![0u8; m.value_len()];
        if !matches!(m.lookup(&key.to_ne_bytes(), &mut v), Ok(true)) {
            return 0;
        }
        v.as_chunks::<8>().0.iter().map(|c| u64::from_ne_bytes(*c)).sum()
    }
}

struct Staged {
    generation: u64,
    half: u32,
    handles: Handles,
    /// Links made by `stage` for hooks that were not attached yet.
    links: BTreeMap<Hook, OwnedFd>,
}

#[derive(Default)]
struct Inner {
    /// A loaded but not yet pinned object (kept between `ident_of` and `stage`).
    fresh: Option<Handles>,
    staged: Option<Staged>,
    ring: Option<RingBuffer>,
    events: Arc<Mutex<Vec<FwEvent>>>,
}

pub struct KernelGuard {
    pin_dir: PathBuf,
    cgroup_root: PathBuf,
    proc_dir: PathBuf,
    state_dir: PathBuf,
    lockdown_file: PathBuf,
    inner: Mutex<Inner>,
}

fn object_hash() -> String {
    sha256_hex(abi::OBJECT)[..16].to_string()
}

fn io(e: std::io::Error, what: &str) -> String {
    format!("{what}: {e}")
}

fn handles_from(maps: BTreeMap<&'static str, Map>, progs: BTreeMap<&'static str, OwnedFd>, fresh: bool) -> Result<Handles, String> {
    let live = maps.get("fw_live").ok_or("map fw_live is missing")?.mmap_u64s().map_err(|e| io(e, "fw_live"))?;
    if live.len() < abi::FW_LIVE_SLOTS as usize {
        return Err("fw_live is too small".into());
    }
    Ok(Handles { maps, progs, live, fresh })
}

impl KernelGuard {
    pub fn new(root: &crate::Config, state_dir: PathBuf) -> Self {
        Self {
            pin_dir: root.path("/sys/fs/bpf/nfua-fw"),
            cgroup_root: root.path("/sys/fs/cgroup"),
            proc_dir: root.path("/proc"),
            state_dir,
            lockdown_file: root.path("/sys/kernel/security/lockdown"),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pinned_file(&self) -> PathBuf {
        self.state_dir.join("kernel.json")
    }

    fn pinned(&self) -> Pinned {
        std::fs::read_to_string(self.pinned_file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save_pinned(&self, p: &Pinned) -> Result<(), String> {
        crate::store::ensure_dir(&self.state_dir, 0o700).map_err(|e| io(e, "appguard state"))?;
        let text = serde_json::to_string_pretty(p).map_err(|e| e.to_string())? + "\n";
        crate::store::write_atomic(&self.pinned_file(), text.as_bytes(), 0o600).map_err(|e| io(e, "kernel.json"))
    }

    /// Put kernel.json back as it was (`old` default = there was none).
    fn restore_pinned(&self, old: &Pinned) {
        if *old == Pinned::default() {
            let _ = std::fs::remove_file(self.pinned_file());
        } else {
            let _ = self.save_pinned(old);
        }
    }

    fn next_dir(&self) -> PathBuf {
        let mut name = self.pin_dir.file_name().unwrap_or_default().to_os_string();
        // bpffs refuses names with a dot.
        name.push("-next");
        self.pin_dir.with_file_name(name)
    }

    fn pin(&self, kind: &str, name: &str) -> PathBuf {
        self.pin_dir.join(kind).join(name)
    }

    /// The pinned object of this build, if it is there.
    fn open_pinned(&self) -> Option<Handles> {
        if self.pinned().object != object_hash() {
            return None;
        }
        let mut maps = BTreeMap::new();
        for m in MAPS {
            maps.insert(*m, Map::open_pinned(&self.pin("maps", m)).ok()?);
        }
        let mut progs = BTreeMap::new();
        for p in Hook::ALL.iter().map(|h| h.prog()).chain([ITER_PROG, EXE_ITER_PROG]) {
            progs.insert(p, sys::obj_get(&self.pin("prog", p)).ok()?);
        }
        handles_from(maps, progs, false).ok()
    }

    fn load_fresh() -> Result<Handles, String> {
        let lib = Libbpf::get()?;
        let obj = lib.load(abi::OBJECT)?;
        let mut maps = BTreeMap::new();
        for m in MAPS {
            let fd = obj.map_fd(m).ok_or_else(|| format!("map {m} missing in the object"))?;
            let owned = nfua_bpf::libbpf::dup(fd).map_err(|e| io(e, m))?;
            maps.insert(*m, Map::new(owned).map_err(|e| io(e, m))?);
        }
        let mut progs = BTreeMap::new();
        for p in Hook::ALL.iter().map(|h| h.prog()).chain([ITER_PROG, EXE_ITER_PROG]) {
            let fd = obj.prog_fd(p).ok_or_else(|| format!("program {p} missing in the object"))?;
            progs.insert(p, nfua_bpf::libbpf::dup(fd).map_err(|e| io(e, p))?);
        }
        handles_from(maps, progs, true)
    }

    /// Handles for this build: pinned, already fresh, or loaded now.
    fn handles(&self, inner: &mut Inner) -> Result<Handles, String> {
        if let Some(h) = self.open_pinned() {
            return Ok(h);
        }
        if let Some(h) = inner.fresh.take() {
            return Ok(h);
        }
        Self::load_fresh()
    }

    /// Runtime bits of whatever object is pinned now (any build that has `fw_live`).
    fn pinned_rt(&self) -> u64 {
        Map::open_pinned(&self.pin("maps", "fw_live"))
            .and_then(|m| m.mmap_u64s())
            .ok()
            .and_then(|l| l.get(abi::FW_LIVE_RT as usize).map(|a| a.load(Ordering::SeqCst)))
            .unwrap_or(0)
            & RT_BITS
    }

    fn fill(h: &Handles, half: u32, c: &Compiled) -> Result<(), String> {
        let s = if half == 0 { "a" } else { "b" };
        let apps = h.map(&format!("fw_apps_{s}"))?;
        let rules = h.map(&format!("fw_rules_{s}"))?;
        let cg = h.map(&format!("fw_cg_{s}"))?;
        let uid = h.map(&format!("fw_uid_{s}"))?;
        for (m, what) in [(apps, "clear apps"), (rules, "clear rules"), (cg, "clear cgroups"), (uid, "clear uids")] {
            m.clear().map_err(|e| io(e, what))?;
        }
        for (k, a) in &c.apps {
            apps.update(abi::bytes(k), abi::bytes(a), sys::BPF_ANY).map_err(|e| io(e, "fw_apps"))?;
        }
        for (id, rs) in &c.rules {
            let v = FwRules::from_slice(rs).ok_or("too many rules for one app")?;
            rules.update(&id.to_ne_bytes(), abi::bytes(&v), sys::BPF_ANY).map_err(|e| io(e, "fw_rules"))?;
        }
        for (g, a) in &c.cgroups {
            cg.update(&g.to_ne_bytes(), abi::bytes(a), sys::BPF_ANY).map_err(|e| io(e, "fw_cg"))?;
        }
        for (u, a) in &c.uids {
            uid.update(&u.to_ne_bytes(), abi::bytes(a), sys::BPF_ANY).map_err(|e| io(e, "fw_uid"))?;
        }
        Ok(())
    }

    fn cgroup_fd(&self) -> Result<OwnedFd, String> {
        std::fs::File::open(&self.cgroup_root).map(OwnedFd::from).map_err(|e| io(e, "cgroup root"))
    }

    fn attach(&self, h: &Handles, hook: Hook) -> Result<OwnedFd, String> {
        let prog = h.prog(hook.prog())?;
        let cg = if hook.attach_type().needs_cgroup() { Some(self.cgroup_fd()?) } else { None };
        sys::link_create(prog, cg.as_ref().map(|f| f.as_fd()), hook.attach_type())
            .map_err(|e| io(e, &format!("attach {}", hook.name())))
    }

    fn mkdirs(dir: &Path) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;
        for d in [dir.to_path_buf(), dir.join("maps"), dir.join("prog"), dir.join("links")] {
            match std::fs::DirBuilder::new().mode(0o700).create(&d) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(io(e, "bpffs folder")),
                _ => {}
            }
        }
        Ok(())
    }

    /// Detach a pinned link right away, then remove its pin.
    fn unpin_link(path: &Path) -> std::io::Result<()> {
        if let Ok(link) = sys::obj_get(path) {
            // Socket hooks stop at once; exec hooks (no detach) go with their last reference.
            let _ = sys::link_detach(link.as_fd());
        }
        std::fs::remove_file(path)
    }

    /// Remove every pin below `dir` (links first, so hooks go before their maps) and `dir`.
    fn remove_pins_in(dir: &Path) -> Vec<String> {
        let mut bad = Vec::new();
        for kind in ["links", "maps", "prog"] {
            let sub = dir.join(kind);
            for e in std::fs::read_dir(&sub).into_iter().flatten().flatten() {
                let r = if kind == "links" { Self::unpin_link(&e.path()) } else { std::fs::remove_file(e.path()) };
                if let Err(err) = r {
                    bad.push(format!("{}: {err}", e.path().display()));
                }
            }
            let _ = std::fs::remove_dir(&sub);
        }
        let _ = std::fs::remove_dir(dir);
        bad
    }

    fn remove_pins(&self) -> Vec<String> {
        let mut bad = Self::remove_pins_in(&self.next_dir());
        bad.extend(Self::remove_pins_in(&self.pin_dir));
        bad
    }

    /// Pin every map, program and link of a fresh object below `dir`.
    fn pin_all(h: &Handles, links: &BTreeMap<Hook, OwnedFd>, dir: &Path) -> Result<(), String> {
        Self::mkdirs(dir)?;
        for (name, m) in &h.maps {
            sys::obj_pin(m.as_fd(), &dir.join("maps").join(name)).map_err(|e| io(e, &format!("pin {name}")))?;
        }
        for (name, fd) in &h.progs {
            sys::obj_pin(fd.as_fd(), &dir.join("prog").join(name)).map_err(|e| io(e, &format!("pin {name}")))?;
        }
        for (hook, fd) in links {
            sys::obj_pin(fd.as_fd(), &dir.join("links").join(hook.name()))
                .map_err(|e| io(e, &format!("pin link {}", hook.name())))?;
        }
        Ok(())
    }

    /// Exec stamps of running processes, from the pinned build into a new one with the same
    /// stamp layout (a new build would otherwise forget every launcher and stamp).
    fn carry_stamps(&self, to: &Map) {
        if self.pinned().stamp_abi != abi::FW_STAMP_ABI {
            return;
        }
        let Ok(from) = Map::open_pinned(&self.pin("maps", "fw_stamp")) else { return };
        if from.value_len() != to.value_len() || from.key_size() != 4 || to.key_size() != 4 {
            return;
        }
        let mut v = vec![0u8; from.value_len()];
        for e in std::fs::read_dir(&self.proc_dir).into_iter().flatten().flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else { continue };
            // SAFETY: pidfd_open has no memory arguments; the fd is owned right away.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd < 0 {
                continue;
            }
            // SAFETY: a fresh fd from the kernel.
            let pidfd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd as i32) };
            let key = (pidfd.as_raw_fd() as u32).to_ne_bytes();
            if matches!(from.lookup(&key, &mut v), Ok(true)) {
                // A stamp the new build already made itself is newer: keep it.
                let _ = to.update(&key, &v, sys::BPF_NOEXIST);
            }
        }
    }

    /// The links of this build that are pinned now.
    fn pinned_hooks(&self) -> BTreeSet<Hook> {
        Hook::ALL.iter().copied().filter(|hk| self.pin("links", hk.name()).exists()).collect()
    }
}

impl Guard for KernelGuard {
    fn status(&self) -> KernelStatus {
        let lockdown = std::fs::read_to_string(&self.lockdown_file).map(|t| super::lockdown_mode(&t)).unwrap_or_else(|_| "none".into());
        let mut st = KernelStatus { lockdown, ..KernelStatus::default() };
        if let Err(e) = Libbpf::get() {
            st.error = e;
            return st;
        }
        let Some(h) = self.open_pinned() else { return st };
        let pinned = self.pinned();
        st.loaded = true;
        st.hooks = self.pinned_hooks().iter().map(|hk| hk.name().to_string()).collect();
        let (generation, half) = abi::split_word(h.word());
        st.generation = generation;
        if let Ok(cfg) = h.cfg(half) {
            st.mode = cfg.mode;
            st.flags = cfg.flags | (h.rt().load(Ordering::SeqCst) & RT_BITS) as u32;
            if generation != 0 && cfg.generation != generation {
                st.error = format!("half {half} holds generation {} but generation {generation} is published", cfg.generation);
            }
        }
        if st.error.is_empty() && st.generation != pinned.generation {
            st.error = format!(
                "the kernel runs generation {} but generation {} was recorded",
                st.generation, pinned.generation
            );
        }
        for (i, name) in STAT_NAMES.iter().enumerate() {
            st.stats.insert(name.to_string(), h.sum_percpu_u64("fw_stats", i as u32));
        }
        st
    }

    fn ident_of(&self, path: &Path) -> std::io::Result<FwIdent> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file"));
        }
        let mut inner = self.lock();
        let iter = match self.open_pinned() {
            Some(h) => h,
            None => match inner.fresh.take().map(Ok).unwrap_or_else(Self::load_fresh) {
                Ok(h) => h,
                // No programs here: stat of the file already open is the best there is.
                Err(_) => return super::ident::ident_stat_fd(&file),
            },
        };
        // SAFETY: gettid has no failure mode.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        let result = iter
            .prog(ITER_PROG)
            .map_err(std::io::Error::other)
            .and_then(|p| sys::link_create_task_iter(p, tid))
            .and_then(|link| sys::iter_read(link.as_fd(), 1 << 20));
        if iter.fresh {
            inner.fresh = Some(iter);
        }
        let bytes = result?;
        let want = file.as_raw_fd() as u32;
        bytes
            .as_chunks::<{ abi::FW_SIZEOF_ITER_REC }>()
            .0
            .iter()
            .filter_map(|c| abi::read::<FwIterRec>(c))
            .find(|r| r.magic == abi::FW_ITER_MAGIC && r.fd == want)
            .map(|r| FwIdent::new(r.dev, r.ino, r.gen))
            .ok_or_else(|| std::io::Error::other("the identity iterator did not report the file"))
    }

    fn stage(&self, c: &Compiled, generation: u64) -> Result<(), String> {
        let mut inner = self.lock();
        inner.staged = None;
        if c.is_empty() {
            // Nothing to load: commit removes what is there.
            return Ok(());
        }
        if generation == 0 || generation >= 1 << 62 {
            return Err(format!("generation {generation} cannot be published"));
        }
        if !sys::is_bpffs(&self.pin_dir.parent().map(Path::to_path_buf).unwrap_or_default()) {
            return Err("the BPF file system is not mounted at /sys/fs/bpf".into());
        }
        let h = self.handles(&mut inner)?;
        let word = h.word();
        let half = if word == 0 { 0 } else { 1 - abi::split_word(word).1 };
        // A program that read the word before the last switch may still be using this half.
        h.sync()?;
        Self::fill(&h, half, c)?;
        h.write_cfg(half, &FwCfg { mode: c.mode, flags: c.flags, generation })?;
        let mut want = c.hooks.clone();
        let rt = if h.fresh { self.pinned_rt() } else { h.rt().load(Ordering::SeqCst) & RT_BITS };
        if rt & u64::from(abi::FWC_MONITOR) != 0 {
            want.insert(Hook::SockCreate);
        }
        let mut links = BTreeMap::new();
        for hook in want {
            if h.fresh || !self.pin("links", hook.name()).exists() {
                links.insert(hook, self.attach(&h, hook)?);
            }
        }
        inner.staged = Some(Staged { generation, half, handles: h, links });
        Ok(())
    }

    fn commit(&self, c: &Compiled, generation: u64) -> Result<(), String> {
        let mut inner = self.lock();
        if c.is_empty() {
            inner.staged = None;
            inner.ring = None;
            let bad = self.remove_pins();
            let _ = std::fs::remove_file(self.pinned_file());
            return if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) };
        }
        let staged = inner.staged.take().ok_or("nothing was staged")?;
        if staged.generation != generation {
            return Err("a different generation was staged".into());
        }
        let h = &staged.handles;
        let word = abi::live_word(generation, staged.half);
        let old = self.pinned();
        let new = Pinned {
            object: object_hash(),
            generation,
            hooks: c.hooks.clone(),
            mode: c.mode,
            flags: c.flags,
            stamp_abi: abi::FW_STAMP_ABI,
        };

        if !h.fresh {
            // 1. Pin the new links. Until the switch they read the old half: nothing changes yet.
            let mut pinned_now: Vec<PathBuf> = Vec::new();
            for (hook, fd) in &staged.links {
                let path = self.pin("links", hook.name());
                if let Err(e) = sys::obj_pin(fd.as_fd(), &path) {
                    for p in &pinned_now {
                        let _ = Self::unpin_link(p);
                    }
                    return Err(io(e, &format!("pin link {}", hook.name())));
                }
                pinned_now.push(path);
            }
            // 2. Record, then switch in one store.
            if let Err(e) = self.save_pinned(&new) {
                for p in &pinned_now {
                    let _ = Self::unpin_link(p);
                }
                return Err(e);
            }
            h.publish(word);
        } else {
            // 1. The whole new build beside the old one; its links are attached already but
            //    see no published word, so they allow until the switch.
            let next = self.next_dir();
            let _ = Self::remove_pins_in(&next);
            if let Err(e) = Self::pin_all(h, &staged.links, &next) {
                let _ = Self::remove_pins_in(&next);
                return Err(e);
            }
            if let Ok(stamps) = h.map("fw_stamp") {
                self.carry_stamps(stamps);
            }
            h.rt().store(self.pinned_rt(), Ordering::SeqCst);
            // 2. Record and switch: both builds enforce until the old one goes.
            if let Err(e) = self.save_pinned(&new) {
                let _ = Self::remove_pins_in(&next);
                return Err(e);
            }
            h.publish(word);
            // 3. The new build takes the place of the old one in one rename.
            let swapped = if self.pin_dir.exists() {
                rename_exchange(&next, &self.pin_dir)
            } else {
                std::fs::rename(&next, &self.pin_dir)
            };
            if let Err(e) = swapped {
                h.publish(0);
                self.restore_pinned(&old);
                let _ = h.sync();
                let _ = Self::remove_pins_in(&next);
                return Err(io(e, "switch to the new build"));
            }
            inner.ring = None;
            // `next` holds the old build now: removing its pins detaches its hooks.
            let _ = h.sync();
            let _ = Self::remove_pins_in(&next);
        }
        // 3. Nothing reads the old word any more; hooks the new ruleset does not need go.
        let _ = h.sync();
        let monitor = h.rt().load(Ordering::SeqCst) & u64::from(abi::FWC_MONITOR) != 0;
        for hook in Hook::ALL {
            let needed = c.hooks.contains(&hook) || (monitor && hook == Hook::SockCreate);
            if !needed {
                let _ = Self::unpin_link(&self.pin("links", hook.name()));
            }
        }
        Ok(())
    }

    fn abandon(&self, _c: &Compiled) {
        // Dropping the staged links detaches them; the published half was never touched.
        self.lock().staged = None;
    }

    fn unload(&self) -> Result<(), String> {
        let mut inner = self.lock();
        inner.staged = None;
        inner.fresh = None;
        inner.ring = None;
        let bad = self.remove_pins();
        let _ = std::fs::remove_file(self.pinned_file());
        if bad.is_empty() {
            Ok(())
        } else {
            Err(bad.join("; "))
        }
    }

    fn set_monitor(&self, on: bool) -> Result<(), String> {
        let mut inner = self.lock();
        let Some(h) = self.open_pinned() else { return Ok(()) };
        if on {
            h.rt().fetch_or(RT_BITS, Ordering::SeqCst);
            if !self.pin("links", Hook::SockCreate.name()).exists() {
                let link = self.attach(&h, Hook::SockCreate)?;
                sys::obj_pin(link.as_fd(), &self.pin("links", Hook::SockCreate.name())).map_err(|e| io(e, "pin"))?;
            }
        } else {
            h.rt().fetch_and(!RT_BITS, Ordering::SeqCst);
            if !self.pinned().hooks.contains(&Hook::SockCreate) {
                let _ = Self::unpin_link(&self.pin("links", Hook::SockCreate.name()));
            }
            inner.ring = None;
        }
        Ok(())
    }

    fn hits(&self) -> BTreeMap<u32, (u64, u64)> {
        let mut out = BTreeMap::new();
        let Some(h) = self.open_pinned() else { return out };
        let Ok(m) = h.map("fw_hits") else { return out };
        let Ok(keys) = m.keys() else { return out };
        let mut v = vec![0u8; m.value_len()];
        let stride = abi::FW_SIZEOF_HIT.div_ceil(8) * 8;
        for k in keys {
            if matches!(m.lookup(&k, &mut v), Ok(true)) {
                let (mut count, mut last) = (0u64, 0u64);
                for c in v.chunks_exact(stride).filter_map(abi::read::<FwHit>) {
                    count += c.count;
                    last = last.max(c.last_ns);
                }
                out.insert(u32::from_ne_bytes([k[0], k[1], k[2], k[3]]), (count, last));
            }
        }
        out
    }

    fn sk_map(&self) -> Option<(u32, OwnedFd)> {
        let m = Map::open_pinned(&self.pin("maps", "fw_sk")).ok()?;
        Some((m.id(), m.try_clone_fd().ok()?))
    }

    fn drain_events(&self) -> Vec<FwEvent> {
        let mut inner = self.lock();
        if inner.ring.is_none() {
            let Ok(lib) = Libbpf::get() else { return Vec::new() };
            let Ok(map) = sys::obj_get(&self.pin("maps", "fw_events")) else { return Vec::new() };
            let sink_events = inner.events.clone();
            let sink: nfua_bpf::libbpf::Sink = Box::new(move |b: &[u8]| {
                if let Some(e) = abi::read::<FwEvent>(b) {
                    let mut v = sink_events.lock().unwrap_or_else(PoisonError::into_inner);
                    if v.len() < 4096 {
                        v.push(e);
                    }
                }
            });
            inner.ring = RingBuffer::new(lib, map, sink).ok();
        }
        if let Some(r) = inner.ring.as_mut() {
            r.consume();
        }
        let ev = inner.events.clone();
        let mut v = ev.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *v)
    }

    fn exe_idents(&self) -> Option<std::collections::HashMap<u32, FwIdent>> {
        let prog = sys::obj_get(&self.pin("prog", EXE_ITER_PROG)).ok()?;
        let link = sys::link_create_task_iter(prog.as_fd(), 0).ok()?;
        let bytes = sys::iter_read(link.as_fd(), 8 << 20).ok()?;
        Some(
            bytes
                .as_chunks::<{ abi::FW_SIZEOF_ITER_REC }>()
                .0
                .iter()
                .filter_map(|c| abi::read::<FwIterRec>(c))
                .filter(|r| r.magic == abi::FW_EXE_MAGIC)
                .map(|r| (r.fd, FwIdent::new(r.dev, r.ino, r.gen)))
                .collect(),
        )
    }
}

/// Swap two directory entries in one step (`renameat2(RENAME_EXCHANGE)`).
fn rename_exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: two NUL-terminated paths; no other memory is touched.
    let rc = unsafe { libc::renameat2(libc::AT_FDCWD, ca.as_ptr(), libc::AT_FDCWD, cb.as_ptr(), libc::RENAME_EXCHANGE) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Identity of an app record for the window (`FwApp` is plain data).
pub fn app_json(a: &FwApp) -> serde_json::Value {
    serde_json::json!({"app_id": a.app_id, "flags": a.flags})
}
