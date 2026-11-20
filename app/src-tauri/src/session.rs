//! Windows asking the app to close, which is not the user closing the window.
//!
//! Closing the window hides to the tray on purpose: downloads carry on, and
//! the tray is where quitting lives. Windows asks a question that looks the
//! same for quite different reasons, though, and those deserve the opposite
//! answer. A sign-out, a restart, and an installer replacing this very
//! program all send the session-end handshake, and a program that answers
//! "yes, close me" and then stays open is simply refusing.
//!
//! That refusal had a cost worth naming. An installer closes a running copy
//! through the Restart Manager, which asks and then waits for the process to
//! leave of its own accord. This one never left, so a silent install gave up
//! and reported success having installed nothing — which made the app
//! impossible to update in place, and would have made the new-release notice
//! hand people an installer that quietly did nothing.
//!
//! `tao` leaves `WM_QUERYENDSESSION` alone deliberately, and on
//! `WM_ENDSESSION` it tears down its event loop and trusts Windows to end the
//! process. That trust is well placed at a sign-out, where Windows does
//! exactly that. The Restart Manager does not. So the last step is taken
//! here.

use tauri::AppHandle;

/// Arranges for the app to leave when Windows asks it to.
pub fn watch(app: &AppHandle) {
    platform::watch(app);
}

#[cfg(windows)]
mod platform {
    use std::sync::OnceLock;

    use tauri::{AppHandle, Manager};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::WM_ENDSESSION;

    use crate::state::AppState;

    /// A window procedure is a bare function that cannot be handed anything,
    /// so what it needs waits for it here.
    static APP: OnceLock<AppHandle> = OnceLock::new();

    /// Tells this subclass apart from any other on the same window.
    const ID: usize = 1;

    pub fn watch(app: &AppHandle) {
        let Some(window) = app.get_webview_window("main") else {
            return;
        };
        let Ok(handle) = window.hwnd() else {
            return;
        };
        // Tauri is built against an older release of the `windows` crate than
        // this program is, so its `HWND` is a different type around the same
        // raw pointer. Rebuilding it is the whole of the conversion.
        let window = HWND(handle.0);

        // Set before the subclass, never after: the procedure can be called
        // the instant it is installed, and an empty handle then would mean
        // leaving without folding the log.
        if APP.set(app.clone()).is_err() {
            return;
        }

        // SAFETY: `window` is this app's own main window and lives as long as
        // the process, and `on_message` has the signature Windows calls a
        // subclass procedure with.
        unsafe {
            let _ = SetWindowSubclass(window, Some(on_message), ID, 0);
        }
    }

    unsafe extern "system" fn on_message(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        // tao first. `WM_ENDSESSION` is where it ends its own event loop, and
        // that is what carries Tauri's exit event round to the checkpoint.
        let answer = unsafe { DefSubclassProc(window, message, wparam, lparam) };

        // False here means a shutdown somebody asked about was called off.
        if message == WM_ENDSESSION && wparam.0 != 0 {
            if let Some(app) = APP.get() {
                // Again, and harmlessly: folding the write-ahead log twice
                // costs nothing, while reaching this line without it having
                // happened would cost the newest rows in the history.
                app.state::<AppState>().engine.checkpoint();
            }
            // Not `AppHandle::exit`, which asks the event loop to wind down:
            // the event loop is this call, and nothing will pump it once this
            // returns. Windows ends the process itself at a sign-out, so this
            // line is reached only for an installer that is still waiting.
            std::process::exit(0);
        }
        answer
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn watch(_app: &tauri::AppHandle) {}
}
