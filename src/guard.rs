//! Display guard: while a virtual monitor is attached, Windows sometimes drops
//! a real monitor from the desktop when a monitor is added (the virtual one,
//! or another screen plugged in later) and moves all open windows onto the
//! remaining screens. The guard notices that, extends the desktop again, puts
//! the windows back where they were and re-applies the virtual monitor's mode
//! if Windows reset it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

use crate::display;

static ENABLED: AtomicBool = AtomicBool::new(true);

/// `--no-auto-extend` turns the guard off.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The mode the virtual monitor should have.
#[derive(Clone)]
pub struct Wanted {
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    pub scale_percent: u32,
}

pub struct Guard {
    stop: Arc<AtomicBool>,
    wanted: Arc<Mutex<Option<Wanted>>>,
    handle: Option<JoinHandle<()>>,
    last_pos: Arc<Mutex<Option<(i32, i32)>>>,
}

impl Guard {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wanted = Arc::new(Mutex::new(None));
        let last_pos = Arc::new(Mutex::new(None));
        let (s, w, lp) = (stop.clone(), wanted.clone(), last_pos.clone());
        let handle = std::thread::Builder::new().name("display-guard".into()).spawn(move || watch(s, w, lp)).ok();
        Self { stop, wanted, handle, last_pos }
    }

    /// Top-left corner the virtual monitor had the last time the guard looked.
    pub fn last_position(&self) -> Option<(i32, i32)> {
        *self.last_pos.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_wanted(&self, w: Wanted) {
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) = Some(w);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn active_set(state: &[(String, bool)]) -> HashSet<String> {
    state.iter().filter(|(_, a)| *a).map(|(p, _)| p.clone()).collect()
}

fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let end = Instant::now() + total;
    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn watch(stop: Arc<AtomicBool>, wanted: Arc<Mutex<Option<Wanted>>>, last_pos: Arc<Mutex<Option<(i32, i32)>>>) {
    let mut snapshot = take_windows();
    let mut prev_active = active_set(&display::real_targets());
    let mut last_fix: Option<Instant> = None;
    let mut last_mode_fix: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        sleep_unless_stopped(&stop, Duration::from_secs(1));
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(w) = wanted.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if let Some(m) = display::monitors().into_iter().find(|m| m.device_name == w.device_name) {
                *last_pos.lock().unwrap_or_else(|e| e.into_inner()) = Some((m.rect.left, m.rect.top));
            }
        }
        let state = display::real_targets();
        // A real monitor that is still connected but no longer on the desktop.
        let dropped = prev_active.iter().any(|p| state.iter().any(|(q, a)| q == p && !*a));
        if dropped && last_fix.map_or(true, |t| t.elapsed() > Duration::from_secs(5)) {
            info!("a real monitor dropped off the desktop; extending the desktop again");
            if let Err(e) = display::extend_all() {
                warn!("{e:#}");
            }
            sleep_unless_stopped(&stop, Duration::from_millis(2500));
            let moved = restore_windows(&snapshot);
            if moved > 0 {
                info!("moved {moved} window(s) back to where they were");
            }
            last_fix = Some(Instant::now());
            prev_active = active_set(&display::real_targets());
        } else {
            if !dropped {
                snapshot = take_windows();
            }
            prev_active = active_set(&state);
        }

        // Windows resets the virtual monitor's mode on some topology changes.
        let w = wanted.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(w) = w {
            if last_mode_fix.map_or(true, |t| t.elapsed() > Duration::from_secs(5)) {
                if let Some(m) = display::monitors().into_iter().find(|m| m.device_name == w.device_name) {
                    if m.size() != (w.width, w.height) {
                        info!("{} was reset to {}x{}; setting {}x{} again", w.device_name, m.size().0, m.size().1, w.width, w.height);
                        if let Err(e) = display::set_mode(&w.device_name, w.width, w.height, w.hz, None) {
                            warn!("{e:#}");
                        }
                        if let Err(e) = display::set_scaling(&w.device_name, w.scale_percent) {
                            warn!("{e:#}");
                        }
                        last_mode_fix = Some(Instant::now());
                    }
                }
            }
        }
    }
}

struct Win {
    hwnd: isize,
    rect: RECT,
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = unsafe { &mut *(lparam.0 as *mut Vec<Win>) };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        if GetWindowTextLengthW(hwnd) == 0 || GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            return true.into();
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return true.into();
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() && rect.right > rect.left && rect.bottom > rect.top {
            out.push(Win { hwnd: hwnd.0 as isize, rect });
        }
    }
    true.into()
}

fn take_windows() -> Vec<Win> {
    let mut v: Vec<Win> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut v as *mut Vec<Win> as isize));
    }
    v
}

/// A window that sat on a monitor: position relative to the monitor's origin.
pub struct SavedWindow {
    hwnd: isize,
    dx: i32,
    dy: i32,
    zoomed: bool,
}

/// Remembers the windows whose top-left corner lies on `monitor` (desktop rect).
pub fn save_windows_on(monitor: &RECT) -> Vec<SavedWindow> {
    take_windows()
        .into_iter()
        .filter(|w| {
            w.rect.left >= monitor.left - 8
                && w.rect.left < monitor.right
                && w.rect.top >= monitor.top - 8
                && w.rect.top < monitor.bottom
        })
        .map(|w| SavedWindow {
            hwnd: w.hwnd,
            dx: w.rect.left - monitor.left,
            dy: w.rect.top - monitor.top,
            zoomed: unsafe { IsZoomed(HWND(w.hwnd as *mut core::ffi::c_void)).as_bool() },
        })
        .collect()
}

/// Puts saved windows back onto the monitor, wherever it sits now.
pub fn restore_windows_on(saved: &[SavedWindow], monitor: &RECT) -> usize {
    let mut n = 0;
    for w in saved {
        let hwnd = HWND(w.hwnd as *mut core::ffi::c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                continue;
            }
            if w.zoomed {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            if SetWindowPos(hwnd, None, monitor.left + w.dx, monitor.top + w.dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE).is_ok() {
                n += 1;
                if w.zoomed {
                    let _ = ShowWindow(hwnd, SW_MAXIMIZE);
                }
            }
        }
    }
    n
}

/// Moves windows that are no longer where the snapshot saw them back.
fn restore_windows(snapshot: &[Win]) -> usize {
    let mut n = 0;
    for w in snapshot {
        let hwnd = HWND(w.hwnd as *mut core::ffi::c_void);
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                continue;
            }
            let mut cur = RECT::default();
            if GetWindowRect(hwnd, &mut cur).is_err() || (cur.left, cur.top) == (w.rect.left, w.rect.top) {
                continue;
            }
            if SetWindowPos(hwnd, None, w.rect.left, w.rect.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE).is_ok() {
                n += 1;
            }
        }
    }
    n
}
