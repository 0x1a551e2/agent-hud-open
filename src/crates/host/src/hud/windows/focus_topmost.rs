//! Keep the Windows HUD topmost only while Antigravity or Codex holds focus.
//! When focus moves elsewhere, drop the topmost flag and place the HUD (and
//! any Acrylic glass backdrops under it) behind other normal windows so it never
//! overlays unrelated apps.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, PoisonError},
};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible, SetWindowPos,
            HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_SHOWWINDOW,
        },
    },
};

#[derive(Default)]
struct WindowZState {
    last_foreground: isize,
    topmost: Option<bool>,
}

fn states() -> &'static Mutex<HashMap<isize, WindowZState>> {
    static STATES: OnceLock<Mutex<HashMap<isize, WindowZState>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn is_topmost(hud: HWND) -> bool {
    let hud_raw = hud.0 as isize;
    states()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&hud_raw)
        .and_then(|state| state.topmost)
        .unwrap_or(false)
}

pub(in crate::hud) fn sync_window(window: &tauri::WebviewWindow, force: bool, show: bool) {
    let Ok(raw_handle) = window.hwnd() else {
        return;
    };
    let hud_raw = raw_handle.0 as isize;
    let hud = HWND(hud_raw as *mut core::ffi::c_void);
    let foreground = unsafe { GetForegroundWindow() };
    let fg_raw = foreground.0 as isize;

    let mut map = states().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = map.entry(hud_raw).or_default();
    if !force && fg_raw == entry.last_foreground {
        return;
    }

    let should_topmost = if foreground.is_invalid() {
        entry.topmost.unwrap_or(false)
    } else if foreground == hud {
        entry.topmost.unwrap_or(true)
    } else {
        foreground_is_target(foreground)
    };

    let changed = entry.topmost != Some(should_topmost);
    entry.last_foreground = fg_raw;
    entry.topmost = Some(should_topmost);
    drop(map);

    if !force && !changed {
        return;
    }

    let apply = move || {
        let hud = HWND(hud_raw as *mut core::ffi::c_void);
        if show && !unsafe { IsWindowVisible(hud).as_bool() } {
            return;
        }
        apply_z_order(hud, should_topmost, show);
        super::backdrop::restack(hud, should_topmost);
    };
    if let Err(error) = window.run_on_main_thread(apply) {
        eprintln!("Agent HUD topmost: {error}");
    }
}

fn apply_z_order(hud: HWND, topmost: bool, show: bool) {
    let base = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let flags = if show { base | SWP_SHOWWINDOW } else { base };
    unsafe {
        if topmost {
            let _ = SetWindowPos(hud, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        } else {
            let _ = SetWindowPos(hud, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(hud, Some(HWND_BOTTOM), 0, 0, 0, 0, base);
        }
    }
}

fn foreground_is_target(foreground: HWND) -> bool {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(foreground, Some(std::ptr::from_mut(&mut pid)));
    }
    if pid == 0 {
        return false;
    }
    let Some(image_path) = process_image_path(pid) else {
        return false;
    };
    is_target_image_path(&image_path)
}

fn process_image_path(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    let _ = unsafe { CloseHandle(handle) };
    if !ok || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buffer[..len as usize]))
}

fn is_target_image_path(path: &str) -> bool {
    let normalized = path.to_ascii_lowercase().replace('\\', "/");
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    matches!(file_name, "antigravity.exe" | "agy.exe" | "codex.exe")
        || normalized.contains("openai.codex")
        || (file_name == "chatgpt.exe" && normalized.contains("/codex/"))
}

#[cfg(test)]
mod tests {
    use super::is_target_image_path;

    #[test]
    fn matches_antigravity_and_codex_executables() {
        assert!(is_target_image_path(
            r"C:\Users\Tom\AppData\Local\Programs\antigravity\Antigravity.exe"
        ));
        assert!(is_target_image_path(
            r"C:\Users\Tom\AppData\Local\Programs\antigravity\agy.exe"
        ));
        assert!(is_target_image_path(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1117.4957.0_x64__2p2nqsd0c76g0\app\Codex.exe"
        ));
        assert!(is_target_image_path(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1117.4957.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe"
        ));
    }

    #[test]
    fn ignores_unrelated_applications() {
        assert!(!is_target_image_path(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(!is_target_image_path(r"C:\Windows\explorer.exe"));
        assert!(!is_target_image_path(
            r"C:\Program Files\OpenAI\ChatGPT\ChatGPT.exe"
        ));
        assert!(!is_target_image_path(
            r"C:\Users\Tom\AppData\Local\Agent HUD\Agent HUD.exe"
        ));
    }
}
