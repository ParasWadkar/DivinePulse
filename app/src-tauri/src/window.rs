//! Where the window was, and what it is made of.
//!
//! Kept by the app rather than by the page: both have to be settled before
//! there is a page to ask, or the window opens in one place and jumps to
//! another.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::utils::config::WindowEffectsConfig;
use tauri::window::Effect;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewWindow};

/// What is remembered between runs. Physical pixels, because that is what
/// Windows reports and scaling them twice is how a window grows a little on
/// every start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Remembered {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub maximized: bool,
    /// Windows 11's translucent backdrop. Decided as the window is made, so
    /// changing it waits for the next start.
    pub mica: bool,
}

/// A screen, as far as finding a window on it goes.
#[derive(Debug, Clone, Copy)]
struct Screen {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

/// Whether enough of the title bar would be on a screen to take hold of.
///
/// A window remembered on a monitor that has since been unplugged is one
/// nobody can get back, so it is put where Windows would put a new one.
fn reachable(at: &Remembered, screens: &[Screen]) -> bool {
    const GRAB: i64 = 80;
    screens.iter().any(|screen| {
        let (left, right) = (i64::from(at.x), i64::from(at.x) + i64::from(at.width));
        let (start, end) = (i64::from(screen.x), i64::from(screen.x) + i64::from(screen.width));
        let across = right.min(end) - left.max(start);
        let top = i64::from(at.y) - i64::from(screen.y);
        across >= GRAB && top >= -8 && top <= i64::from(screen.height) - GRAB
    })
}

fn file() -> PathBuf {
    idm_ipc::state_dir().join("window.json")
}

/// The last known shape, kept up to date as it changes and written down when
/// the window closes.
pub struct Shape(Mutex<Remembered>);

impl Shape {
    pub fn load() -> Self {
        // Unreadable is the same as absent. This is a convenience, and a
        // default window is a perfectly good one.
        let last = std::fs::read(file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self(Mutex::new(last))
    }

    pub fn get(&self) -> Remembered {
        self.0.lock().map(|shape| *shape).unwrap_or_default()
    }

    fn change(&self, how: impl FnOnce(&mut Remembered)) {
        if let Ok(mut shape) = self.0.lock() {
            how(&mut shape);
        }
    }

    pub fn save(&self) {
        let Ok(text) = serde_json::to_vec_pretty(&self.get()) else { return };
        if let Err(error) = std::fs::write(file(), text) {
            tracing::warn!(%error, "could not remember where the window was");
        }
    }

    pub fn set_mica(&self, on: bool) {
        self.change(|shape| shape.mica = on);
        self.save();
    }

    /// Takes note of where the window is now.
    pub fn note(&self, window: &tauri::Window) {
        // Minimised, Windows reports a tiny window far off every screen;
        // hidden, there is nothing to note.
        if window.is_minimized().unwrap_or(true) || !window.is_visible().unwrap_or(false) {
            return;
        }
        let maximized = window.is_maximized().unwrap_or(false);
        let (size, place) = (window.inner_size(), window.outer_position());
        self.change(|shape| {
            shape.maximized = maximized;
            // The size to go back to, not the size of the screen: a window
            // closed maximised should still have somewhere to shrink to.
            if let (false, Ok(size), Ok(place)) = (maximized, size, place) {
                (shape.width, shape.height) = (size.width, size.height);
                (shape.x, shape.y) = (place.x, place.y);
            }
        });
    }
}

/// Makes the window, the shape and material it last was.
pub fn open(app: &AppHandle, hidden: bool) -> tauri::Result<WebviewWindow> {
    let last = app.state::<Shape>().get();
    let config =
        app.config().app.windows.first().cloned().ok_or_else(|| tauri::Error::WindowNotFound)?;

    // Hidden until it is where it belongs.
    let mut builder = tauri::WebviewWindowBuilder::from_config(app, &config)?.visible(false);
    if last.mica {
        // Only then: a transparent window is a different kind of window to
        // Windows, and nobody who has not asked for this should get it.
        builder = builder
            .transparent(true)
            .effects(WindowEffectsConfig { effects: vec![Effect::Mica], ..Default::default() });
    }
    let window = builder.build()?;

    if last.width > 0 && last.height > 0 {
        let screens: Vec<Screen> = window
            .available_monitors()?
            .iter()
            .map(|monitor| Screen {
                x: monitor.position().x,
                y: monitor.position().y,
                width: monitor.size().width,
                height: monitor.size().height,
            })
            .collect();
        window.set_size(PhysicalSize::new(last.width, last.height))?;
        if reachable(&last, &screens) {
            window.set_position(PhysicalPosition::new(last.x, last.y))?;
        }
        if last.maximized {
            window.maximize()?;
        }
    }
    if !hidden {
        window.show()?;
    }
    Ok(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: Screen = Screen { x: 0, y: 0, width: 1920, height: 1080 };
    const BESIDE_IT: Screen = Screen { x: 1920, y: 0, width: 2560, height: 1440 };

    fn at(x: i32, y: i32) -> Remembered {
        Remembered { width: 1040, height: 680, x, y, ..Default::default() }
    }

    #[test]
    fn a_window_on_a_screen_that_has_gone_is_not_put_back_there() {
        assert!(reachable(&at(2400, 200), &[LAPTOP, BESIDE_IT]));
        assert!(!reachable(&at(2400, 200), &[LAPTOP]));
        assert!(!reachable(&at(2400, 200), &[]));
    }

    #[test]
    fn what_matters_is_whether_the_title_bar_can_be_reached() {
        assert!(reachable(&at(-900, 40), &[LAPTOP]), "140px still on screen");
        assert!(!reachable(&at(-1000, 40), &[LAPTOP]), "40px is not enough to grab");
        assert!(!reachable(&at(100, 1060), &[LAPTOP]), "only a sliver above the taskbar");
        assert!(!reachable(&at(100, -300), &[LAPTOP]), "the title bar is above the screen");
        // Windows places a maximised or snapped window a few pixels outside.
        assert!(reachable(&at(-8, -8), &[LAPTOP]));
    }

    #[test]
    fn a_file_from_another_version_still_gives_what_it_can() {
        let old: Remembered = serde_json::from_str(r#"{"width": 900, "future": 1}"#).unwrap();
        assert_eq!((old.width, old.mica), (900, false));
    }
}
