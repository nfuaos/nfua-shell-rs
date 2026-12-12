//! The frame proof: a borderless fullscreen window with a Direct3D 11 flip-model swap chain
//! (`DXGI_SWAP_EFFECT_FLIP_DISCARD`) that presents every refresh (`Present(1, 0)`) and reads
//! `GetFrameStatistics` after each one. A fullscreen flip-model window is what Windows promotes
//! to independent flip; `IDXGISwapChainMedia` says whether it was.
//!
//! It runs until [`crate::frames::MIN_PROOF_NS`] of real samples are in (at most
//! [`MAX_RUN_NS`]); Esc ends it early and uncertified. Closing the probe while it runs ends it
//! too: the `WM_QUIT` it sees is posted again for the main loop.
//!
//! The display changing under the proof ends it as incomplete at once ([`Abort`]): a resize
//! (`WM_SIZE` to another size, `WM_DISPLAYCHANGE`), a minimize, and a positive
//! `DXGI_STATUS_OCCLUDED` from `Present` (nothing reaches the screen, so the statistics would
//! describe frames nobody saw). Running out of time before 10 s of samples is incomplete too.
//! A new proof always starts with a new window, swap chain, buffers and timing.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

use crate::devices::{qpc_freq, qpc_to_ns};
use crate::ffi::*;
use crate::frames::{FrameStats, Sample, MIN_PROOF_NS};

/// Longest a proof may take to collect its samples (after the warm-up).
pub const MAX_RUN_NS: u64 = 16_000_000_000;

/// Why a proof ended before its 10 s of samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abort {
    Escape,
    Closed,
    Timeout,
    Resized,
    Minimized,
    Occluded,
}

impl Abort {
    /// The English reason (the window translates it).
    pub fn reason(self) -> &'static str {
        match self {
            Abort::Escape => "stopped with Esc",
            Abort::Closed => "the probe was closed",
            Abort::Timeout => "timed out before 10 s of samples",
            Abort::Resized => "the display changed size",
            Abort::Minimized => "the proof window was minimized",
            Abort::Occluded => "the proof window was hidden (occluded)",
        }
    }
}

/// A finished proof.
pub struct Proof {
    pub stats: FrameStats,
    /// Esc, a close, a display change, or the time limit before 10 s of samples.
    pub stopped_early: bool,
    /// What cut it short.
    pub abort: Option<Abort>,
    /// Refresh rates of the output's modes at the proof's resolution (exact fractions).
    pub mode_hz: Vec<f64>,
}

thread_local! {
    static STOP: Cell<Option<Abort>> = const { Cell::new(None) };
    /// The client size the swap chain was made for (0 × 0 before it exists).
    static SIZE: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
}

/// The first reason wins.
fn stop(why: Abort) {
    STOP.with(|s| {
        if s.get().is_none() {
            s.set(Some(why));
        }
    });
}

unsafe extern "system" fn proof_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN if w == VK_ESCAPE => {
            stop(Abort::Escape);
            0
        }
        WM_CLOSE => {
            stop(Abort::Closed);
            0
        }
        WM_SIZE => {
            let size = ((l & 0xffff) as i32, ((l >> 16) & 0xffff) as i32);
            let want = SIZE.with(Cell::get);
            if w == SIZE_MINIMIZED {
                stop(Abort::Minimized);
            } else if want != (0, 0) && size != want {
                stop(Abort::Resized);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_DISPLAYCHANGE => {
            if SIZE.with(Cell::get) != (0, 0) {
                stop(Abort::Resized);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// COM pointers released on drop.
struct Com(*mut c_void);

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: a reference this code owns (or null).
        unsafe { release(self.0) };
    }
}

struct Win(HWND);

impl Drop for Win {
    fn drop(&mut self) {
        // SAFETY: our own window.
        unsafe { DestroyWindow(self.0) };
    }
}

fn hr(what: &str, r: HRESULT) -> Result<(), String> {
    if r < 0 {
        Err(format!("{what} failed (0x{:08X})", r as u32))
    } else {
        Ok(())
    }
}

/// Refresh rates of `sc`'s output at `w × h`, from its mode list.
///
/// # Safety
/// `sc` is a live `IDXGISwapChain1`.
unsafe fn mode_rates(sc: *mut c_void, w: u32, h: u32) -> Vec<f64> {
    let containing: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(sc, slot::GET_CONTAINING_OUTPUT));
    let mut out: *mut c_void = null_mut();
    if containing(sc, &mut out) < 0 || out.is_null() {
        return Vec::new();
    }
    let out = Com(out);
    let list: unsafe extern "system" fn(*mut c_void, u32, u32, *mut u32, *mut DXGI_MODE_DESC) -> HRESULT = std::mem::transmute(vfn(out.0, slot::GET_DISPLAY_MODE_LIST));
    let mut rates = Vec::new();
    for format in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM] {
        let mut n: u32 = 0;
        if list(out.0, format, 0, &mut n, null_mut()) < 0 || n == 0 || n > 4096 {
            continue;
        }
        let mut modes = vec![DXGI_MODE_DESC::default(); n as usize];
        if list(out.0, format, 0, &mut n, modes.as_mut_ptr()) < 0 {
            continue;
        }
        modes.truncate(n as usize);
        for m in modes.iter().filter(|m| m.Width == w && m.Height == h && m.RefreshRate.Denominator > 0) {
            let hz = f64::from(m.RefreshRate.Numerator) / f64::from(m.RefreshRate.Denominator);
            if hz.is_finite() && hz > 0.0 && !rates.iter().any(|&r: &f64| (r - hz).abs() < 1e-6) {
                rates.push(hz);
            }
        }
        if !rates.is_empty() {
            break;
        }
    }
    rates
}

/// Run the proof (Esc stops it early); `period_ns` is the display mode's nominal refresh
/// period. Messages of every window keep being dispatched while it runs.
pub fn run(period_ns: u64) -> Result<Proof, String> {
    STOP.with(|s| s.set(None));
    SIZE.with(|s| s.set((0, 0)));
    // SAFETY: Win32 / COM calls with checked results; every object is owned by a guard.
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide("NfuaLatencyProbeProof");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(proof_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: LoadImageW(inst, IDI_APPICON, IMAGE_ICON, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON), LR_DEFAULTCOLOR),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: LoadImageW(inst, IDI_APPICON, IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR),
        };
        RegisterClassExW(&wc);
        let (w, h) = (GetSystemMetrics(0).max(64), GetSystemMetrics(1).max(64));
        let title = wide("NFUA Latency Probe");
        let win = Win(CreateWindowExW(WS_EX_TOPMOST, class.as_ptr(), title.as_ptr(), WS_POPUP | WS_VISIBLE, 0, 0, w, h, null_mut(), null_mut(), inst, null_mut()));
        if win.0.is_null() {
            return Err("cannot create the proof window".into());
        }
        crate::dress_window(win.0);
        SetForegroundWindow(win.0);
        let mut dev: *mut c_void = null_mut();
        let mut ctx: *mut c_void = null_mut();
        let mut level: u32 = 0;
        hr(
            "D3D11CreateDevice",
            D3D11CreateDevice(null_mut(), D3D_DRIVER_TYPE_HARDWARE, null_mut(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, null(), 0, D3D11_SDK_VERSION, &mut dev, &mut level, &mut ctx),
        )?;
        let (dev, ctx) = (Com(dev), Com(ctx));
        let dxgi_dev = Com(query(dev.0, &IID_IDXGIDEVICE).ok_or("no IDXGIDevice")?);
        let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(dxgi_dev.0, slot::GET_ADAPTER));
        let mut adapter: *mut c_void = null_mut();
        hr("GetAdapter", get_adapter(dxgi_dev.0, &mut adapter))?;
        let adapter = Com(adapter);
        let get_parent: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(adapter.0, slot::GET_PARENT));
        let mut factory: *mut c_void = null_mut();
        hr("IDXGIFactory2", get_parent(adapter.0, &IID_IDXGIFACTORY2, &mut factory))?;
        let factory = Com(factory);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: 0,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: 0,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: 0,
            Flags: 0,
        };
        type CreateForHwnd = unsafe extern "system" fn(*mut c_void, *mut c_void, HWND, *const DXGI_SWAP_CHAIN_DESC1, *const c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
        let create: CreateForHwnd = std::mem::transmute(vfn(factory.0, slot::CREATE_SWAP_CHAIN_FOR_HWND));
        let mut sc: *mut c_void = null_mut();
        hr("CreateSwapChainForHwnd", create(factory.0, dev.0, win.0, &desc, null(), null_mut(), &mut sc))?;
        let sc = Com(sc);
        let get_buffer: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::GET_BUFFER));
        let mut tex: *mut c_void = null_mut();
        hr("GetBuffer", get_buffer(sc.0, 0, &IID_ID3D11TEXTURE2D, &mut tex))?;
        let tex = Com(tex);
        let create_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> HRESULT = std::mem::transmute(vfn(dev.0, slot::CREATE_RENDER_TARGET_VIEW));
        let mut rtv: *mut c_void = null_mut();
        hr("CreateRenderTargetView", create_rtv(dev.0, tex.0, null(), &mut rtv))?;
        let rtv = Com(rtv);
        let clear: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) = std::mem::transmute(vfn(ctx.0, slot::CLEAR_RENDER_TARGET_VIEW));
        let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::PRESENT));
        let stats_fn: unsafe extern "system" fn(*mut c_void, *mut DXGI_FRAME_STATISTICS) -> HRESULT = std::mem::transmute(vfn(sc.0, slot::GET_FRAME_STATISTICS));
        let media = query(sc.0, &IID_IDXGISWAPCHAINMEDIA).map(Com);
        let media_fn: Option<unsafe extern "system" fn(*mut c_void, *mut DXGI_FRAME_STATISTICS_MEDIA) -> HRESULT> =
            media.as_ref().map(|m| std::mem::transmute(vfn(m.0, slot::GET_FRAME_STATISTICS_MEDIA)));

        // From here on a resize is a display change under the proof.
        let mut rc = RECT::default();
        GetClientRect(win.0, &mut rc);
        SIZE.with(|s| s.set((rc.right - rc.left, rc.bottom - rc.top)));
        let mode_hz = mode_rates(sc.0, w as u32, h as u32);
        let freq = qpc_freq();
        let mut st = FrameStats::new(period_ns);
        let mut any_stats = false;
        let mut quit = false;
        ShowCursor(0);
        let start = crate::devices::qpc_ns();
        // DWM needs a moment to promote the window to independent flip: the first half second is
        // not counted.
        let warmup = start + 500_000_000;
        let end = warmup + MAX_RUN_NS;
        let mut frame = 0u64;
        let mut msg: MSG = std::mem::zeroed();
        loop {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    // The probe was closed: stop, and leave the quit for the main loop.
                    quit = true;
                    PostQuitMessage(msg.wParam as i32);
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let now = crate::devices::qpc_ns();
            if IsIconic(win.0) != 0 {
                stop(Abort::Minimized);
            }
            if quit {
                stop(Abort::Closed);
            }
            if now >= end && st.covered_ns() < MIN_PROOF_NS {
                stop(Abort::Timeout);
            }
            if STOP.with(Cell::get).is_some() || st.covered_ns() >= MIN_PROOF_NS {
                break;
            }
            // Two near-black shades: a new frame every refresh, no strobe.
            let shade = if frame.is_multiple_of(2) { [0.063, 0.071, 0.086, 1.0] } else { [0.078, 0.086, 0.102, 1.0] };
            clear(ctx.0, rtv.0, &shade);
            let r = present(sc.0, 1, 0);
            if r < 0 {
                ShowCursor(1);
                SIZE.with(|s| s.set((0, 0)));
                return Err(format!("Present failed (0x{:08X})", r as u32));
            }
            if r == DXGI_STATUS_OCCLUDED {
                // Nothing of this frame reaches the screen: the proof ends here, incomplete.
                stop(Abort::Occluded);
                continue;
            }
            frame += 1;
            let (r, sample) = match media_fn {
                Some(f) => {
                    let mut m = DXGI_FRAME_STATISTICS_MEDIA::default();
                    let r = f(media.as_ref().map_or(null_mut(), |m| m.0), &mut m);
                    (
                        r,
                        Sample {
                            present: m.PresentCount,
                            present_refresh: m.PresentRefreshCount,
                            sync: m.SyncRefreshCount,
                            qpc_ns: qpc_to_ns(m.SyncQPCTime, freq),
                            mode: Some(m.CompositionMode),
                        },
                    )
                }
                None => {
                    let mut s = DXGI_FRAME_STATISTICS::default();
                    let r = stats_fn(sc.0, &mut s);
                    (
                        r,
                        Sample {
                            present: s.PresentCount,
                            present_refresh: s.PresentRefreshCount,
                            sync: s.SyncRefreshCount,
                            qpc_ns: qpc_to_ns(s.SyncQPCTime, freq),
                            mode: None,
                        },
                    )
                }
            };
            if now < warmup {
                continue;
            }
            if r == DXGI_ERROR_FRAME_STATISTICS_DISJOINT {
                if any_stats {
                    st.disjoint();
                }
            } else if r >= 0 && sample.sync > 0 && sample.present_refresh > 0 && sample.qpc_ns > 0 {
                any_stats = true;
                st.on_sample(sample);
            }
        }
        ShowCursor(1);
        SIZE.with(|s| s.set((0, 0)));
        let abort = STOP.with(Cell::get);
        let stopped_early = abort.is_some() || st.covered_ns() < MIN_PROOF_NS;
        if !any_stats {
            return Err("DXGI gave no frame statistics (remote session or no display output?)".into());
        }
        Ok(Proof { stats: st, stopped_early, abort, mode_hz })
    }
}
