//! The Raw Input thread: a message-only window (`HWND_MESSAGE`) registered for mouse raw input
//! with `RIDEV_INPUTSINK`, on its own thread at `THREAD_PRIORITY_TIME_CRITICAL` (or `HIGHEST`).
//!
//! It does nothing but read: no painting, no registry, no network. Each `WM_INPUT` is stamped on
//! QPC the moment the thread gets it, the queued packets are drained with it, and the batch goes
//! into the shared [`InputState`] under a short lock. The window copies that state on its own
//! timer; the thread only posts it a wakeup when the window is not already ticking.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use crate::devices::{self, qpc_ns};
use crate::ffi::*;
use crate::input::InputState;

/// Posted to the probe window: new packets were measured (`wParam` 0) or the mice changed (1).
pub const WM_APP_INPUT: u32 = WM_APP + 2;

pub struct Shared {
    pub state: Mutex<InputState>,
    /// The probe window to wake.
    ui: AtomicUsize,
    /// A wakeup is posted and not yet handled: never more than one in the queue.
    pub posted: AtomicBool,
    /// The window repaints on its timer anyway: no wakeups needed.
    pub ui_ticking: AtomicBool,
    /// The message-only window, to close it.
    input_hwnd: AtomicUsize,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, InputState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake_ui(&self, what: WPARAM) {
        let ui = self.ui.load(Ordering::Acquire);
        if ui == 0 {
            return;
        }
        if what == 0 && (self.ui_ticking.load(Ordering::Acquire) || self.posted.swap(true, Ordering::AcqRel)) {
            return;
        }
        // SAFETY: posting to a window handle; a stale handle only makes the call fail.
        unsafe { PostMessageW(ui as HWND, WM_APP_INPUT, what, 0) };
    }
}

pub struct InputThread {
    pub shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

thread_local! {
    static CTX: std::cell::RefCell<Option<(Arc<Shared>, Vec<u64>)>> = const { std::cell::RefCell::new(None) };
}

unsafe extern "system" fn input_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            // The receipt stamp: before anything is read.
            let t = qpc_ns();
            CTX.with(|c| {
                if let Some((shared, buf)) = c.borrow_mut().as_mut() {
                    let read = devices::read_wakeup(l, buf);
                    let measured = {
                        let mut st = shared.lock();
                        if read.broken {
                            st.read_error();
                        }
                        st.on_wakeup(t, &read.packets)
                    };
                    if measured {
                        shared.wake_ui(0);
                    }
                }
            });
            // WM_INPUT must reach DefWindowProc so the system frees the input.
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_INPUT_DEVICE_CHANGE => {
            CTX.with(|c| {
                if let Some((shared, _)) = c.borrow().as_ref() {
                    if w == GIDC_REMOVAL {
                        // `lParam` is the removed device: release it before the window lists
                        // the mice again (a dead pick or Auto lock must not stick).
                        shared.lock().device_removed(l as usize);
                    }
                    shared.wake_ui(1);
                }
            });
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

impl InputThread {
    /// Start reading for the probe window `ui`. Registration failures are not fatal: they land
    /// in `InputState::error` for the window to show.
    pub fn start(ui: HWND) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(InputState::new()),
            ui: AtomicUsize::new(ui as usize),
            posted: AtomicBool::new(false),
            ui_ticking: AtomicBool::new(false),
            input_hwnd: AtomicUsize::new(0),
        });
        let s2 = Arc::clone(&shared);
        let handle = std::thread::Builder::new().name("raw-input".into()).spawn(move || run(s2))?;
        Ok(Self { shared, handle: Some(handle) })
    }
}

impl Drop for InputThread {
    fn drop(&mut self) {
        self.shared.ui.store(0, Ordering::Release);
        let h = self.shared.input_hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: the thread's own window; WM_CLOSE ends its message loop.
            unsafe { PostMessageW(h as HWND, WM_CLOSE, 0, 0) };
            if let Some(t) = self.handle.take() {
                let _ = t.join();
            }
        }
    }
}

fn fail(shared: &Shared, what: String) {
    shared.lock().error = Some(what);
    shared.wake_ui(1);
}

fn run(shared: Arc<Shared>) {
    // SAFETY: Win32 window and message loop owned by this thread.
    unsafe {
        // Highest priority the normal priority class allows; HIGHEST if that is refused.
        let me = GetCurrentThread();
        if SetThreadPriority(me, THREAD_PRIORITY_TIME_CRITICAL) == 0 {
            SetThreadPriority(me, THREAD_PRIORITY_HIGHEST);
        }
        let inst = GetModuleHandleW(null());
        let class = wide("NfuaLatencyProbeRawInput");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(input_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: inst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        if RegisterClassExW(&wc) == 0 {
            fail(&shared, format!("Raw input window class failed ({})", GetLastError()));
            return;
        }
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), inst, null_mut());
        if hwnd.is_null() {
            fail(&shared, format!("Raw input window failed ({})", GetLastError()));
            return;
        }
        CTX.with(|c| *c.borrow_mut() = Some((Arc::clone(&shared), vec![0u64; 512])));
        shared.input_hwnd.store(hwnd as usize, Ordering::Release);
        if let Err(code) = devices::register(hwnd) {
            fail(&shared, format!("RegisterRawInputDevices failed ({code}): no mouse input can be read"));
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
        CTX.with(|c| c.borrow_mut().take());
    }
}
