//! Игровое окно и единственное, что CLI нужно от него — передний план.
//!
//! Игра читает клавиатуру через `DirectInput::GetDeviceState` и рано выходит, когда
//! её окно не foreground. Значит, для скрипта с `restart` мало подать биты пада:
//! шаги меню (DIK-стрелки) дойдут, только пока игра владеет фокусом. Редактор
//! делает это же (`game_window::focus_and_settle`) перед прогоном.
//!
//! На Windows окно поднимается Win32-вызовами, как и раньше. На Linux (Wayland,
//! Omarchy/Hyprland) — через `hyprctl`: окно игры под Wine/XWayland тоже является
//! клиентом Hyprland, и `dispatch focuswindow address:<addr>` переводит на него
//! фокус так же, как клик по нему в композиторе.

use std::time::Duration;

/// The window title the game runs under (used by the Linux/Hyprland matcher; Windows passes the
/// same literal to `FindWindowW`).
#[cfg(not(windows))]
pub const TITLE: &str = "METAL GEAR RISING: REVENGEANCE";

/// Активирует окно и даёт игре пару кадров, чтобы подхватить активацию.
pub fn focus_and_settle(settle_ms: u64) -> bool {
    let focused = activate(3);
    std::thread::sleep(Duration::from_millis(settle_ms));
    focused
}

#[cfg(windows)]
mod platform {
    use super::*;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, GetForegroundWindow, SW_RESTORE, SetForegroundWindow,
        ShowWindow,
    };
    use windows::core::w;

    /// Выводит окно игры на передний план, сколько попыток потребуется.
    ///
    /// `false`, если игры нет вовсе — вызывающий скажет об этом, а не сделает вид,
    /// что ввод дойдёт.
    pub fn activate(tries: usize) -> bool {
        let Ok(window) = find() else {
            return false;
        };

        for attempt in 0..tries {
            // SAFETY: window — хендл из find(); ShowWindow принимает любой HWND, ошибка игнорируется.
            unsafe {
                let _ = ShowWindow(window, SW_RESTORE);
            }

            if foreground() == window {
                return true;
            }

            // SAFETY: тот же живой HWND; вызовы z-order/фокуса best-effort, ошибки игнорируются.
            unsafe {
                let _ = BringWindowToTop(window);
                let _ = SetForegroundWindow(window);
                let _ = SetActiveWindow(window);
            }

            if foreground() == window {
                return true;
            }

            std::thread::sleep(Duration::from_millis(300 * (attempt as u64 + 1)));
        }

        foreground() == window
    }

    fn find() -> windows::core::Result<HWND> {
        // SAFETY: FindWindowW — только чтение; литерал заголовка нуль-терминирован.
        unsafe { FindWindowW(None, w!("METAL GEAR RISING: REVENGEANCE")) }
    }

    fn foreground() -> HWND {
        // SAFETY: GetForegroundWindow не имеет предусловий и не может упасть.
        unsafe { GetForegroundWindow() }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    use std::env;
    use std::path::PathBuf;
    use std::process::Command;

    use serde_json::Value;

    /// Выводит окно игры на передний план, сколько попыток потребуется.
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

    /// Hyprland 0.57+ takes dispatchers as Lua (`hl.dsp.focus({ window = ... })`); older
    /// versions take the classic `focuswindow address:...` spelling. Try the new form first and
    /// fall back, so the same tool works across Omarchy updates.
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

    /// `HYPRLAND_INSTANCE_SIGNATURE` is inherited by terminal-launched tools, but an
    /// IDE/daemon-launched process may not have it: recover it from the runtime socket dir.
    fn instance_signature() -> Option<String> {
        if let Ok(signature) = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            && !signature.is_empty()
        {
            return Some(signature);
        }

        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/run/user/1000"));
        let hypr_dir = runtime.join("hypr");
        let entries = std::fs::read_dir(hypr_dir).ok()?;
        for entry in entries.flatten() {
            if entry.path().join(".socket.sock").exists() {
                return entry.file_name().into_string().ok();
            }
        }
        None
    }
}

pub use platform::activate;
