//! The game's window, and the one thing the editor needs from it: the foreground.
//!
//! The game reads its keyboard through `DirectInput::GetDeviceState` and gives up early when its
//! window is not foreground — so a script that presses pad buttons is not enough: the menu steps a
//! `restart` plays arrive only while the game owns the input focus. That is a measured trap in the
//! python tools, and the editor is the same client.
//!
//! On Windows the window is raised through Win32 calls exactly as before. On Linux (Wayland,
//! Omarchy/Hyprland) it is focused through `hyprctl`: the game window under Wine/XWayland is a
//! Hyprland client too, and `dispatch focuswindow address:<addr>` gives it keyboard focus the same
//! way clicking it in the compositor does. (`SetForegroundWindow` alone is refused unless the
//! calling process already owns the foreground; the Windows implementation retries as before.)

use std::time::Duration;

/// The window title the game runs under (used by the Linux/Hyprland matcher; Windows passes the
/// same literal to `FindWindowW`).
#[cfg(not(windows))]
pub const TITLE: &str = "METAL GEAR RISING: REVENGEANCE";

/// Activates the window and gives the game a few frames to pick the activation up.
pub fn focus_and_settle(settle_ms: u64) -> bool {
    let focused = activate(3);
    std::thread::sleep(Duration::from_millis(settle_ms));
    focused
}

#[cfg(windows)]
mod platform {
    use super::*;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, SetActiveWindow};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        SW_RESTORE, SetForegroundWindow, ShowWindow,
    };
    use windows::core::w;

    /// Brings the game's window to the foreground, through as many attempts as it takes.
    ///
    /// Returns whether it worked: a game that is not running at all answers `false`, and the caller
    /// says so instead of pretending the input will land.
    pub fn activate(tries: usize) -> bool {
        let Ok(window) = find() else {
            return false;
        };

        for attempt in 0..tries {
            // SAFETY: `window` is the live handle from `find`; ShowWindow accepts any HWND and is
            // best-effort.
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
            }

            if foreground() == window {
                return true;
            }

            // SAFETY: same live HWND; z-order/foreground calls are best-effort and their errors are
            // ignored.
            unsafe {
                // Pushing the window to the top of the z-order first is what makes the following
                // foreground request likely to be granted: a window that is already on top is one the
                // user is plausibly looking at.
                let _ = BringWindowToTop(window);
                let _ = SetForegroundWindow(window);
                let _ = SetActiveWindow(window);

                // The game itself has to own the focus, not merely be on top: `GetForegroundWindow` is
                // the question the DirectInput poll asks, and the comparison below is what reads it.
                let _ = GetForegroundWindow();
            }

            if foreground() == window {
                return true;
            }

            std::thread::sleep(std::time::Duration::from_millis(300 * (attempt as u64 + 1)));
        }

        foreground() == window
    }

    /// Whether the game's window exists at all — the cheap check a pane can make without touching
    /// focus.
    pub fn running() -> bool {
        find().is_ok()
    }

    fn find() -> windows::core::Result<HWND> {
        // SAFETY: FindWindowW only queries the desktop; the title literal is NUL-terminated.
        unsafe { FindWindowW(None, w!("METAL GEAR RISING: REVENGEANCE")) }
    }

    fn foreground() -> HWND {
        // SAFETY: GetForegroundWindow has no preconditions and cannot fail.
        unsafe { GetForegroundWindow() }
    }

    /// Whether a window is minimised — a game that is cannot take focus until it is restored, which
    /// [`activate`] does.
    pub fn minimised(window: HWND) -> bool {
        // SAFETY: IsIconic only reads window state; an invalid handle returns false.
        unsafe { IsIconic(window).as_bool() }
    }

    /// The window handle as a number, for callers that only need to compare two of them.
    pub fn handle_value() -> Option<isize> {
        find().ok().map(|window| window.0 as isize)
    }

    /// The thread that owns a window — the pair `AttachThreadInput` needs, and the value that says
    /// whether the game's input queue and this process's are already joined.
    pub fn owning_thread(window: HWND) -> u32 {
        // SAFETY: GetWindowThreadProcessId reads the owner of `window`; we pass no out-pointer.
        unsafe { GetWindowThreadProcessId(window, None) }
    }

    /// Whatever window currently owns the keyboard focus.
    pub fn active_window() -> HWND {
        // SAFETY: GetActiveWindow has no preconditions and cannot fail.
        unsafe { GetActiveWindow() }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    use std::env;
    use std::path::PathBuf;
    use std::process::Command;

    use serde_json::Value;

    /// Brings the game's window to the foreground through Hyprland's IPC.
    pub fn activate(tries: usize) -> bool {
        for attempt in 0..tries {
            let Some(address) = window_address() else {
                return false;
            };

            focus_window(&address);

            if active_address().as_deref() == Some(address.as_str()) {
                return true;
            }

            std::thread::sleep(Duration::from_millis(300 * (attempt as u64 + 1)));
        }

        window_address()
            .zip(active_address())
            .is_some_and(|(window, active)| window == active)
    }

    /// Whether the game's window exists in the compositor.
    pub fn running() -> bool {
        window_address().is_some()
    }

    fn window_address() -> Option<String> {
        let clients = hyprctl(&["clients", "-j"])?;
        let clients: Vec<Value> = serde_json::from_str(json_slice(&clients)).ok()?;

        clients.iter().find_map(|client| {
            let title = client.get("title").and_then(Value::as_str).unwrap_or("");
            let class = client.get("class").and_then(Value::as_str).unwrap_or("");
            let initial_title = client
                .get("initialTitle")
                .and_then(Value::as_str)
                .unwrap_or("");
            let initial_class = client
                .get("initialClass")
                .and_then(Value::as_str)
                .unwrap_or("");

            let matches = [title, class, initial_title, initial_class]
                .into_iter()
                .any(|value| {
                    value.eq_ignore_ascii_case(TITLE)
                        || value.to_lowercase().contains("metal gear rising")
                });

            matches
                .then(|| client.get("address").and_then(Value::as_str))
                .flatten()
                .map(str::to_owned)
        })
    }

    fn active_address() -> Option<String> {
        let active = hyprctl(&["activewindow", "-j"])?;
        let value: Value = serde_json::from_str(json_slice(&active)).ok()?;
        value
            .get("address")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Hyprland 0.57+ dispatchers are Lua expressions; older versions use `focuswindow`.
    fn focus_window(address: &str) {
        let lua = format!("hl.dsp.focus({{ window = \"address:{address}\" }})");
        if hyprctl(&["dispatch", &lua]).is_some_and(|out| out.trim_start().starts_with("ok")) {
            return;
        }
        let _ = hyprctl(&["dispatch", "focuswindow", &format!("address:{address}")]);
    }

    fn json_slice(text: &str) -> &str {
        let trimmed = text.trim();
        if trimmed.starts_with('[') || trimmed.starts_with('{') {
            return trimmed;
        }
        let start = trimmed.find(['[', '{']).unwrap_or(0);
        let end = trimmed
            .rfind([']', '}'])
            .map(|index| index + 1)
            .unwrap_or(trimmed.len());
        &trimmed[start.min(end)..end]
    }

    fn hyprctl(args: &[&str]) -> Option<String> {
        let mut command = Command::new("hyprctl");
        command.args(args);
        if let Some(signature) = instance_signature() {
            command.env("HYPRLAND_INSTANCE_SIGNATURE", signature);
        }
        let output = command.output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    fn instance_signature() -> Option<String> {
        if let Ok(signature) = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            && !signature.is_empty()
        {
            return Some(signature);
        }

        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/run/user/1000"));
        let entries = std::fs::read_dir(runtime.join("hypr")).ok()?;
        for entry in entries.flatten() {
            if entry.path().join(".socket.sock").exists() {
                return entry.file_name().into_string().ok();
            }
        }
        None
    }
}

pub use platform::{activate, running};
