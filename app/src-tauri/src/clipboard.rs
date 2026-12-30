//! Offers to download an address when one is copied.
//!
//! Only looks when the setting is on, and only ever offers. Nothing copied is
//! kept, logged or fetched unless somebody presses Download, and what a
//! password manager marks as not for others is not read at all.

use std::time::Duration;

use idm_ipc::{Request, Response};
use tauri::{AppHandle, Manager};

use crate::notices::{self, Notice};
use crate::state::AppState;

/// Asking whether it has changed costs next to nothing: Windows keeps a count.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Longer than any address worth having.
const LONGEST: usize = 8192;

/// The address in what was copied, if it looks like something to download.
///
/// An address by itself, and only of a file, a torrent or a video. People copy
/// addresses of pages all day to send to each other, and an offer that is
/// usually wrong is one that gets switched off.
pub fn worth_offering(copied: &str) -> Option<&str> {
    let copied = copied.trim().trim_matches('"');
    if copied.len() > LONGEST || copied.contains(char::is_whitespace) {
        return None;
    }
    if copied.get(..8).is_some_and(|start| start.eq_ignore_ascii_case("magnet:?")) {
        return copied.contains("xt=").then_some(copied);
    }
    let (scheme, rest) = copied.split_once("://")?;
    if !["http", "https", "ftp", "ftps", "sftp"].contains(&scheme.to_ascii_lowercase().as_str()) {
        return None;
    }
    let (before, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = before.split('#').next()?.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");

    let is_video = match host {
        "youtube.com" => {
            path == "watch" && query.split('&').any(|field| field.starts_with("v="))
                || path.strip_prefix("shorts/").is_some_and(|id| !id.is_empty())
        }
        "youtu.be" => !path.is_empty(),
        "vimeo.com" => !path.is_empty() && path.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    };
    let name = path.rsplit('/').next().unwrap_or_default();
    let is_file = [".torrent", ".metalink", ".meta4"]
        .iter()
        .any(|end| name.to_ascii_lowercase().ends_with(end))
        // Pictures are copied to be looked at, or put somewhere.
        || idm_engine::category::category_for(name).is_some_and(|kind| kind != "Images");
    (is_video || is_file).then_some(copied)
}

/// Watches what is copied for as long as the app runs.
pub async fn watch(app: AppHandle) {
    let mut seen = None;
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        let state = app.state::<AppState>();
        let on = matches!(
            state.request(Request::GetSettings).await,
            Response::Settings(settings) if settings.watch_clipboard
        );
        if !on {
            seen = None;
            continue;
        }
        let now = sequence();
        // What was there before it was switched on was not copied for this.
        if seen.replace(now).is_none_or(|before| before == now) {
            continue;
        }
        let Some(text) = read() else { continue };
        let Some(url) = worth_offering(&text) else { continue };
        // One that is on the list already was most likely copied from it.
        if state.job_list().await.iter().any(|job| job.url == url) {
            continue;
        }
        state.offer(Some(url.to_owned()));
        if !notices::in_front(&app) {
            let notice = Notice {
                title: "Download what you copied?".to_owned(),
                body: url.chars().take(120).collect(),
            };
            if let Err(error) = notices::show(&app, &notice) {
                tracing::warn!(%error, "could not show a notification");
            }
        }
    }
}

#[cfg(windows)]
fn sequence() -> u32 {
    // SAFETY: takes nothing and only reads a counter.
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(not(windows))]
fn sequence() -> u32 {
    0
}

/// The text on the clipboard, unless it was marked as not to be read.
#[cfg(windows)]
fn read() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::core::w;

    const CF_UNICODETEXT: u32 = 13;

    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: made only once it has been opened by this thread.
            let _ = unsafe { CloseClipboard() };
        }
    }

    // SAFETY: the clipboard is opened for as long as `Open` lives, which is
    // longer than the memory it hands out is looked at. That memory is locked
    // while it is read, and no further than the size it says it has.
    unsafe {
        for private in
            [w!("ExcludeClipboardContentFromMonitorProcessing"), w!("Clipboard Viewer Ignore")]
        {
            if IsClipboardFormatAvailable(RegisterClipboardFormatW(private)).is_ok() {
                return None;
            }
        }
        // Whoever copied it may still have it open. Trying again next time
        // would not do: by then it is no longer new.
        let _open = (0..5).find_map(|_| {
            let opened = OpenClipboard(None).is_ok();
            if !opened {
                std::thread::sleep(Duration::from_millis(20));
            }
            opened.then_some(Open)
        })?;
        let memory = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
        let most = (GlobalSize(memory) / 2).min(LONGEST + 1);
        let start = GlobalLock(memory) as *const u16;
        if start.is_null() {
            return None;
        }
        let units = std::slice::from_raw_parts(start, most);
        let end = units.iter().position(|unit| *unit == 0).unwrap_or(most);
        let text = String::from_utf16_lossy(&units[..end]);
        let _ = GlobalUnlock(memory);
        Some(text)
    }
}

#[cfg(not(windows))]
fn read() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::worth_offering;

    #[test]
    fn files_torrents_and_videos_are_offered() {
        for url in [
            "https://example.com/a/setup.exe",
            "https://example.com/a/disk.iso?token=1&b=2",
            "http://example.com/x.torrent",
            "ftp://example.com/pub/book.pdf",
            "magnet:?xt=urn:btih:0123456789012345678901234567890123456789",
            "https://www.youtube.com/watch?app=x&v=abc",
            "https://m.youtube.com/shorts/abc",
            "https://youtu.be/abc?t=4",
            "https://vimeo.com/123456",
        ] {
            assert_eq!(worth_offering(url), Some(url));
        }
        assert_eq!(worth_offering(" https://a.b/c.zip\r\n"), Some("https://a.b/c.zip"));
    }

    #[test]
    fn everything_else_that_is_copied_is_left_alone() {
        for text in [
            "",
            "setup.exe",
            "https://example.com",
            "https://example.com/",
            "https://example.com/news/today",
            "https://example.com/index.html",
            "https://example.com/holiday.jpg",
            "https://example.com/a.zip and https://example.com/b.zip",
            "https://www.youtube.com/",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/@somebody",
            "file:///c:/windows/notepad.exe",
            r"C:\Users\x\setup.exe",
            "javascript://a/b.exe",
            "correct horse battery staple",
            "magnet:?dn=nothing",
        ] {
            assert_eq!(worth_offering(text), None, "{text}");
        }
        let long = format!("https://a.b/{}.zip", "x".repeat(9000));
        assert_eq!(worth_offering(&long), None);
    }
}
