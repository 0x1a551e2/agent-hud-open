//! Whether Settings or Statistics is in sight on Windows. A window on another
//! virtual desktop (DWM cloaked), minimized, or wholly covered by opaque
//! windows above it in Z-order cannot be seen, so its page stays inactive and
//! skips snapshot broadcasts and statistics queries until it becomes visible
//! again.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock, PoisonError,
    },
    time::Duration,
};
use tauri::Manager;
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS},
    UI::WindowsAndMessaging::{
        GetWindow, GetWindowLongW, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE,
        GW_HWNDPREV, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    },
};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const MAX_Z_WALK: usize = 128;
const MAX_FRAGMENTS: usize = 64;

#[derive(Clone, Copy)]
struct Watched {
    hwnd: isize,
    seen: bool,
}

struct Watcher {
    entries: Mutex<HashMap<String, Watched>>,
    wake: Condvar,
    started: AtomicBool,
}

fn watcher() -> &'static Arc<Watcher> {
    static STATE: OnceLock<Arc<Watcher>> = OnceLock::new();
    STATE.get_or_init(|| {
        Arc::new(Watcher {
            entries: Mutex::new(HashMap::new()),
            wake: Condvar::new(),
            started: AtomicBool::new(false),
        })
    })
}

pub(super) fn watch(window: &tauri::WebviewWindow) {
    let Ok(handle) = window.hwnd() else {
        return;
    };
    let label = window.label().to_owned();
    let hwnd = handle.0 as isize;
    let state = watcher();
    {
        let mut entries = state.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.insert(label, Watched { hwnd, seen: true });
        state.wake.notify_one();
    }
    if !state.started.swap(true, Ordering::AcqRel) {
        let app = window.app_handle().clone();
        let shared = Arc::clone(state);
        let _ = std::thread::Builder::new()
            .name("agenthud-sight".into())
            .spawn(move || poll_loop(app, shared));
    }
}

pub(super) fn prune(app: &tauri::AppHandle) {
    let state = watcher();
    let mut entries = state.entries.lock().unwrap_or_else(PoisonError::into_inner);
    entries.retain(|label, _| app.get_webview_window(label).is_some());
}

pub(super) fn seen(label: &str) -> bool {
    let state = watcher();
    let hwnd = {
        let entries = state.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.get(label).map(|entry| entry.hwnd)
    };
    let Some(hwnd) = hwnd else {
        return true;
    };
    let visible = is_window_in_sight(hwnd);
    if let Some(entry) = state
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(label)
    {
        entry.seen = visible;
    }
    visible
}

fn poll_loop(app: tauri::AppHandle, state: Arc<Watcher>) {
    loop {
        let snapshot = {
            let mut entries = state.entries.lock().unwrap_or_else(PoisonError::into_inner);
            while entries.is_empty() {
                entries = state.wake.wait(entries).unwrap_or_else(PoisonError::into_inner);
            }
            (entries, _) = state
                .wake
                .wait_timeout(entries, POLL_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
            entries
                .iter()
                .map(|(label, watched)| (label.clone(), *watched))
                .collect::<Vec<_>>()
        };
        let mut stale = Vec::new();
        let mut changed = Vec::new();
        for (label, watched) in snapshot {
            let hwnd = HWND(watched.hwnd as *mut core::ffi::c_void);
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                stale.push(label);
                continue;
            }
            let now_seen = is_window_in_sight(watched.hwnd);
            if now_seen != watched.seen {
                changed.push((label, now_seen));
            }
        }
        if !stale.is_empty() || !changed.is_empty() {
            let mut entries = state.entries.lock().unwrap_or_else(PoisonError::into_inner);
            for label in stale {
                entries.remove(&label);
            }
            for (label, now_seen) in &changed {
                if let Some(entry) = entries.get_mut(label) {
                    entry.seen = *now_seen;
                }
            }
        }
        for (label, _) in changed {
            crate::activity::notify(&app, &label);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BoxRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl BoxRect {
    fn non_empty(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            std::ptr::from_mut(&mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
    };
    ok && cloaked != 0
}

fn window_bounds(hwnd: HWND) -> Option<BoxRect> {
    let mut rect = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::from_mut(&mut rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            || GetWindowRect(hwnd, &mut rect).is_ok()
    };
    if !ok {
        return None;
    }
    let bounds = BoxRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    bounds.non_empty().then_some(bounds)
}

fn is_window_in_sight(raw_hwnd: isize) -> bool {
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return false;
        }
    }
    if is_cloaked(hwnd) {
        return false;
    }
    let Some(target) = window_bounds(hwnd) else {
        return false;
    };
    let skip_ex = WS_EX_TRANSPARENT.0
        | WS_EX_TOOLWINDOW.0
        | WS_EX_LAYERED.0
        | WS_EX_NOREDIRECTIONBITMAP.0;
    let mut remaining = vec![target];
    let mut cur = hwnd;
    for _ in 0..MAX_Z_WALK {
        let prev = unsafe { GetWindow(cur, GW_HWNDPREV) };
        let Ok(prev) = prev else {
            break;
        };
        if prev.is_invalid() || prev == cur {
            break;
        }
        cur = prev;
        unsafe {
            if !IsWindowVisible(cur).as_bool() || IsIconic(cur).as_bool() {
                continue;
            }
            let ex = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
            if ex & skip_ex != 0 {
                continue;
            }
        }
        if is_cloaked(cur) {
            continue;
        }
        let Some(cover) = window_bounds(cur) else {
            continue;
        };
        remaining = subtract_cover(&remaining, cover);
        if remaining.is_empty() {
            return false;
        }
        if remaining.len() > MAX_FRAGMENTS {
            return true;
        }
    }
    !remaining.is_empty()
}

fn subtract_cover(rects: &[BoxRect], cover: BoxRect) -> Vec<BoxRect> {
    let mut next = Vec::with_capacity(rects.len());
    for &rect in rects {
        let il = rect.left.max(cover.left);
        let it = rect.top.max(cover.top);
        let ir = rect.right.min(cover.right);
        let ib = rect.bottom.min(cover.bottom);
        if il >= ir || it >= ib {
            next.push(rect);
            continue;
        }
        for strip in [
            BoxRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: it,
            },
            BoxRect {
                left: rect.left,
                top: ib,
                right: rect.right,
                bottom: rect.bottom,
            },
            BoxRect {
                left: rect.left,
                top: it,
                right: il,
                bottom: ib,
            },
            BoxRect {
                left: ir,
                top: it,
                right: rect.right,
                bottom: ib,
            },
        ] {
            if strip.non_empty() {
                next.push(strip);
            }
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::{subtract_cover, BoxRect};

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> BoxRect {
        BoxRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn rectangle_subtraction_detects_full_and_partial_occlusion() {
        let target = [r(100, 100, 500, 500)];
        // Single window covering whole target.
        assert!(subtract_cover(&target, r(0, 0, 600, 600)).is_empty());
        // Two side-by-side windows covering target completely.
        let left_half = subtract_cover(&target, r(0, 0, 300, 600));
        assert!(!left_half.is_empty());
        assert!(subtract_cover(&left_half, r(300, 0, 600, 600)).is_empty());
        // Disjoint window leaves target visible.
        assert_eq!(subtract_cover(&target, r(600, 0, 900, 600)), target);
    }
}
