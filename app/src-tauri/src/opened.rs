//! What the shell hands to the app: a double-clicked or dropped `.torrent`, or
//! a magnet link clicked in a browser.
//!
//! When Windows opens a file with a program it starts that program with the
//! file's path as an argument, and a link the same way with its address. For this app that arrives in two ways: as the
//! arguments of a fresh start, or -- when the app is already running in the
//! tray, which is the usual case -- as the arguments of a second launch that
//! the single-instance plugin forwards and then discards. Both go through
//! [`openable`] so they cannot disagree about what counts.
//!
//! The paths are only ever vetted here, never opened: a path taken from a
//! command line is not something to start reading files from on the strength
//! of its name alone. The window asks for them and hands each to the engine,
//! which reads the file and starts the torrent.
//!
//! A file dropped on the window is the same errand arriving by a different
//! road, and [`stage`] puts it back on this one.

use std::path::{Path, PathBuf};

/// How many files one launch may name. Selecting forty torrents in Explorer
/// and pressing Enter does pass forty paths, and that is fine; a command line
/// built to be enormous is not.
const MAX_FILES: usize = 64;

/// Longest path accepted. Windows allows more, but nothing real is this long
/// and the value is shown to the user.
const MAX_PATH_CHARS: usize = 1024;

/// Longest magnet link accepted. One with a long list of trackers runs to a few
/// thousand characters, and Windows stops at 32 thousand for a whole command.
const MAX_MAGNET_CHARS: usize = 16 * 1024;

/// Whether an argument is a magnet link that names something to fetch.
///
/// Any web page can offer one, so it has to be exactly that and nothing else.
fn is_magnet(arg: &str) -> bool {
    arg.len() <= MAX_MAGNET_CHARS
        && matches!(idm_torrent::Source::parse(arg), Some(idm_torrent::Source::Magnet(_)))
}

/// The magnet links and `.torrent` files among a launch's arguments.
///
/// A file is matched on the extension, case-insensitively -- `.TORRENT` is what some
/// downloaders produce -- and only if the path is an existing file. The
/// executable's own path is in the argument list too and is dropped by the
/// extension check, which is simpler than counting arguments and cannot go
/// wrong if the shell ever passes them differently.
pub fn openable<I, S>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .map(|arg| arg.as_ref().trim().trim_matches('"').to_owned())
        .filter(|arg| is_magnet(arg) || is_torrent_file(arg))
        .take(MAX_FILES)
        .collect()
}

fn is_torrent_file(arg: &str) -> bool {
    let path = Path::new(arg);
    arg.chars().count() <= MAX_PATH_CHARS
        && path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("torrent"))
        && path.is_file()
}

/// Largest dropped file accepted.
///
/// A `.torrent` is tens of kilobytes, so this is room for an unusually fat
/// one and a refusal for anything that plainly is not one. The bytes travel
/// through the window to get here, so the cap is what keeps a dropped disc
/// image out of memory; it is not a judgement about the file.
const MAX_DROPPED_BYTES: usize = 10 * 1024 * 1024;

/// How long a staged file is kept before a later drop sweeps it away.
///
/// The engine reads the file once, at the start, and the torrent session
/// keeps its own copy of the metadata from then on -- but there is no moment
/// this module is told that happened. A day is long enough that nothing is
/// ever pulled out from under a download, and short enough that the folder
/// does not grow for the life of the install.
const STAGED_LIFETIME: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Longest file name kept when staging. Anything longer is somebody playing.
const MAX_NAME_CHARS: usize = 200;

/// Writes a dropped file where the engine can read it, and returns the path.
///
/// A file dropped on the window arrives as bytes and nothing else: the
/// webview will not say where it came from, and Tauri's own drag-drop --
/// which would give the path -- cannot be had at the same time as the
/// dragged *links* this window also has to accept. So the bytes are written
/// out and the path handed on, which puts a drop back on the same road as a
/// double-click.
///
/// The name comes from whoever made the file, so only its last component is
/// used, and only after that component has been looked at: a name is not a
/// path and must not be allowed to become one.
pub fn stage(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    // Split on both separators whatever the platform, because the name was
    // made somewhere else and a Windows path reaching a Unix build would
    // otherwise keep its backslashes and arrive here intact.
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    if name.is_empty() || name == "." || name == ".." || name.contains(':') {
        return Err("that file has no name to save it under".into());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err("that file's name is too long".into());
    }
    if !Path::new(name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("torrent")) {
        return Err(format!("{name} is not a .torrent -- paste its address instead"));
    }
    if bytes.is_empty() {
        return Err(format!("{name} is empty"));
    }
    if bytes.len() > MAX_DROPPED_BYTES {
        return Err(format!("{name} is too big to be a torrent"));
    }

    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    sweep(dir);

    // Stamped because two torrents are often both called `download.torrent`,
    // and the name here is nobody's business but this folder's: a torrent is
    // named by its own metadata, never by the file it arrived in. The
    // counter is there because dropping several at once lands them all in
    // the same millisecond, and the clock alone would let them overwrite one
    // another on the way in.
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis())
        .unwrap_or_default();
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!("{stamp}-{seq}-{name}"));
    std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
    Ok(path)
}

/// Removes staged files older than [`STAGED_LIFETIME`].
///
/// Best effort throughout: a file that cannot be read or removed is left
/// where it is. Failing to tidy is not a reason to refuse the drop the user
/// is waiting on.
fn sweep(dir: &Path) {
    sweep_older_than(dir, std::time::SystemTime::now(), STAGED_LIFETIME);
}

/// [`sweep`] with the clock passed in, so a test can reach both answers
/// without having to backdate a file.
fn sweep_older_than(dir: &Path, now: std::time::SystemTime, lifetime: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(modified) = entry.metadata().and_then(|data| data.modified()) else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > lifetime) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(dir: &Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, b"d8:announce0:e").unwrap();
        path.display().to_string()
    }

    #[test]
    fn a_torrent_among_the_arguments_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = file(dir.path(), "ubuntu.torrent");
        let found = openable(["C:\\app\\divinepulse.exe".to_owned(), torrent.clone()]);
        assert_eq!(found, vec![torrent]);
    }

    const MAGNET: &str = "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056";

    #[test]
    fn a_magnet_link_is_taken_whole() {
        let long = format!("{MAGNET}&dn=A+name.torrent&tr=udp%3A%2F%2Ftracker.invalid%3A6969");
        let with_many_trackers = format!("{MAGNET}{}", "&tr=udp%3A%2F%2Ft.invalid".repeat(200));
        assert!(with_many_trackers.len() > MAX_PATH_CHARS);
        for link in
            [MAGNET.to_owned(), MAGNET.replace("magnet", "MAGNET"), long, with_many_trackers]
        {
            let found = openable(["C:\\app\\divinepulse.exe".to_owned(), link.clone()]);
            assert_eq!(found, vec![link]);
        }
    }

    #[test]
    fn what_only_looks_like_a_magnet_link_is_not_one() {
        let endless = format!("{MAGNET}&dn={}", "a".repeat(MAX_MAGNET_CHARS));
        for arg in ["magnet:?dn=nothing", "magnet:", "https://a.invalid/?magnet:?xt=x", &endless] {
            assert!(openable([arg]).is_empty(), "{arg:.60}");
        }
    }

    #[test]
    fn the_extension_is_matched_without_regard_to_case() {
        let dir = tempfile::tempdir().unwrap();
        let upper = file(dir.path(), "SHOUT.TORRENT");
        assert_eq!(openable([upper.clone()]), vec![upper]);
    }

    #[test]
    fn other_files_and_the_executable_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let text = file(dir.path(), "notes.txt");
        let found = openable(["C:\\app\\divinepulse.exe".to_owned(), text, "--hidden".into()]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_torrent_that_does_not_exist_is_ignored() {
        // Nothing is shown for a path that is not there; a stale shortcut or a
        // mistyped argument is not worth a notice.
        assert!(openable(["C:\\nowhere\\ghost.torrent"]).is_empty());
    }

    #[test]
    fn a_directory_named_like_a_torrent_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("trick.torrent");
        std::fs::create_dir(&folder).unwrap();
        assert!(openable([folder.display().to_string()]).is_empty());
    }

    #[test]
    fn quotes_around_a_path_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = file(dir.path(), "quoted.torrent");
        assert_eq!(openable([format!("\"{torrent}\"")]), vec![torrent]);
    }

    #[test]
    fn a_launch_naming_far_too_many_is_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<String> =
            (0..MAX_FILES + 20).map(|n| file(dir.path(), &format!("t{n}.torrent"))).collect();
        assert_eq!(openable(paths).len(), MAX_FILES);
    }

    #[test]
    fn an_absurdly_long_path_is_ignored() {
        let long = format!("C:\\{}.torrent", "a".repeat(MAX_PATH_CHARS));
        assert!(openable([long]).is_empty());
    }

    #[test]
    fn nothing_at_all_is_fine() {
        assert!(openable(Vec::<String>::new()).is_empty());
        assert!(openable([""]).is_empty());
    }

    const TORRENT: &[u8] = b"d8:announce0:e";

    #[test]
    fn a_dropped_torrent_lands_where_a_double_clicked_one_would() {
        // The round trip is the point: what `stage` writes must be something
        // `torrent_files` accepts, or the two roads into the engine disagree.
        let dir = tempfile::tempdir().unwrap();
        let path = stage(dir.path(), "ubuntu.torrent", TORRENT).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), TORRENT);
        assert_eq!(openable([path.display().to_string()]).len(), 1);
    }

    #[test]
    fn a_name_that_is_really_a_path_keeps_only_its_last_part() {
        let dir = tempfile::tempdir().unwrap();
        for attempt in ["../../escape.torrent", r"..\..\escape.torrent", "/etc/escape.torrent"] {
            let path = stage(dir.path(), attempt, TORRENT).unwrap();
            assert_eq!(path.parent(), Some(dir.path()), "{attempt} escaped to {path:?}");
            assert!(path.to_str().unwrap().ends_with("escape.torrent"), "{path:?}");
        }
    }

    #[test]
    fn a_name_with_nothing_usable_in_it_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for attempt in ["", "   ", ".", "..", "C:evil.torrent", "../"] {
            assert!(stage(dir.path(), attempt, TORRENT).is_err(), "{attempt:?} was accepted");
        }
    }

    #[test]
    fn anything_that_is_not_a_torrent_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for attempt in ["notes.txt", "movie.mkv", "torrent", "a.torrent.exe"] {
            assert!(stage(dir.path(), attempt, TORRENT).is_err(), "{attempt} was accepted");
        }
        // The extension is matched the way the rest of this module matches it.
        assert!(stage(dir.path(), "SHOUT.TORRENT", TORRENT).is_ok());
    }

    #[test]
    fn an_empty_or_enormous_drop_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(stage(dir.path(), "empty.torrent", b"").is_err());
        let huge = vec![0u8; MAX_DROPPED_BYTES + 1];
        assert!(stage(dir.path(), "huge.torrent", &huge).is_err());
        // Nothing was written for either, so a refusal costs no disk.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn two_drops_sharing_a_name_do_not_overwrite_each_other() {
        // Dropping several at once puts them all in the same millisecond.
        let dir = tempfile::tempdir().unwrap();
        let first = stage(dir.path(), "download.torrent", b"d4:salt4:oncee").unwrap();
        let second = stage(dir.path(), "download.torrent", b"d4:salt5:twicee").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"d4:salt4:oncee");
        assert_eq!(std::fs::read(&second).unwrap(), b"d4:salt5:twicee");
    }

    #[test]
    fn a_staged_file_is_swept_once_it_is_stale_and_not_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = stage(dir.path(), "old.torrent", TORRENT).unwrap();

        sweep_older_than(dir.path(), std::time::SystemTime::now(), STAGED_LIFETIME);
        assert!(path.exists(), "a fresh file was swept away");

        let later = std::time::SystemTime::now() + STAGED_LIFETIME * 2;
        sweep_older_than(dir.path(), later, STAGED_LIFETIME);
        assert!(!path.exists(), "a stale file was left behind");
    }
}
