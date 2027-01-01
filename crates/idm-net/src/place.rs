//! What a download's file is called, which can change while it is written.
//!
//! A download works in two files named after the one it will become, and gives
//! the first of them its real name at the very end. Windows lets both be
//! renamed with the download still writing to them, so a new name costs
//! nothing: no connection is dropped, and nothing is fetched twice. What it
//! does need is agreement. The name is used by path in two places, when the
//! files are opened and when the last step is taken, and a rename landing in
//! the middle of either would leave one file under each name.
//!
//! So the name lives here, behind a lock that both of those hold.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The working files beside a download, by what is added to its name.
const WORKING: [&str; 2] = ["idmpart", "idmjrn"];

/// Where one download is being written.
#[derive(Debug, Default)]
pub struct Place(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    path: Option<PathBuf>,
    stage: Stage,
    /// Whether what already has the name keeps it. See [`Place::beside`].
    beside: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Finding out what the file is, or in the middle of opening it.
    #[default]
    Opening,
    Open,
    /// It has its real name, and is nobody's work in progress.
    Finished,
}

/// Why a download could not be given another name.
#[derive(Debug, thiserror::Error)]
pub enum RenameError {
    /// It has no file yet. It will in a moment.
    #[error("it is only just starting")]
    TooSoon,
    #[error("it has already finished")]
    TooLate,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Place {
    /// For a download that must not put itself over something else.
    ///
    /// The name was free when the download was given it, which may have been
    /// yesterday. Whatever has been saved under it since is somebody's, and
    /// is not ours to replace: the download is called `name (1)` instead.
    ///
    /// Not what every caller wants. A script that fetches the same file every
    /// night asks for one name and expects to find the new one there.
    pub fn beside() -> Self {
        Self(Mutex::new(State { beside: true, ..State::default() }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing here is left half done by a panic: the path is changed
        // last, once the files have moved.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Says where the download is about to write.
    ///
    /// The answer is where it should: a download that begins its file again
    /// after being renamed goes on under the new name.
    pub fn begin(&self, path: PathBuf) -> PathBuf {
        let mut state = self.state();
        state.stage = Stage::Opening;
        state.path.get_or_insert(path).clone()
    }

    /// Every file is open, so from here on the name may change.
    pub fn opened(&self) {
        self.state().stage = Stage::Open;
    }

    /// Does something with the working file by its path, which stays what it
    /// is for as long as that takes. `None` before [`Place::begin`].
    pub fn with<T>(&self, act: impl FnOnce(&Path) -> T) -> Option<T> {
        let state = self.state();
        state.path.as_deref().map(act)
    }

    /// Takes the last step, and says what the file is called after it.
    ///
    /// The step is given the name the working files go by and the one the
    /// whole file is to have, which are nearly always the same.
    pub fn finish<E>(
        &self,
        fallback: &Path,
        last: impl FnOnce(&Path, &Path) -> Result<(), E>,
    ) -> Result<PathBuf, E> {
        let mut state = self.state();
        let path = state.path.clone().unwrap_or_else(|| fallback.to_path_buf());
        let whole = if state.beside { free_name(&path) } else { path.clone() };
        last(&path, &whole)?;
        state.stage = Stage::Finished;
        Ok(whole)
    }

    /// Gives a download that is under way another name.
    pub fn rename(&self, to: &Path) -> Result<(), RenameError> {
        let mut state = self.state();
        match (state.stage, &state.path) {
            (Stage::Finished, _) => Err(RenameError::TooLate),
            (Stage::Opening, _) | (_, None) => Err(RenameError::TooSoon),
            (Stage::Open, Some(from)) => {
                move_working_files(from, to)?;
                state.path = Some(to.to_path_buf());
                Ok(())
            }
        }
    }
}

/// `report.pdf` and 2 becomes `report (2).pdf`.
///
/// The counter goes before the extension, because a name ending in
/// something other than its extension stops opening in the program that
/// owns it.
pub fn numbered(filename: &str, attempt: u32) -> String {
    match filename.rsplit_once('.') {
        // A leading dot is the whole name, not an extension.
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({attempt}).{extension}"),
        _ => format!("{filename} ({attempt})"),
    }
}

/// This name, or the first one after it that nothing has.
fn free_name(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return path.to_path_buf();
    };
    // Its own working file is beside the first name and is no reason to
    // avoid it. One beside another belongs to another download.
    let taken = |path: &Path| path.symlink_metadata().is_ok();
    if !taken(path) {
        return path.to_path_buf();
    }
    (1..1000)
        .map(|attempt| path.with_file_name(numbered(name, attempt)))
        .find(|other| !taken(other) && !taken(&working_file(other, "idmpart")))
        .unwrap_or_else(|| path.to_path_buf())
}

/// The working file of a download that will be called `path`.
pub fn working_file(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Moves what an unfinished download has on disk to go under another name.
///
/// Both files or neither. One left behind would be a file nobody ever clears
/// up, and bytes that are fetched again.
pub fn move_working_files(from: &Path, to: &Path) -> io::Result<()> {
    let mut moved = Vec::new();
    for suffix in WORKING {
        let (old, new) = (working_file(from, suffix), working_file(to, suffix));
        match rename_patiently(&old, &new) {
            Ok(()) => moved.push((old, new)),
            // Not started, or fetched by something that keeps no journal.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                for (old, new) in moved {
                    let _ = std::fs::rename(new, old);
                }
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Renames, waiting out a virus scanner or an indexer that has the file open
/// this instant.
fn rename_patiently(from: &Path, to: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(error) if tries < 5 && error.kind() == io::ErrorKind::PermissionDenied => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(40));
            }
            // Sharing violation, which has no kind of its own.
            Err(error) if tries < 5 && error.raw_os_error() == Some(32) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(40));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_file_being_written_can_be_renamed_and_goes_on_being_written() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("a.bin"), dir.path().join("b.bin"));
        let place = Place::default();
        assert!(matches!(place.rename(&new), Err(RenameError::TooSoon)));
        assert_eq!(place.begin(old.clone()), old);
        assert!(matches!(place.rename(&new), Err(RenameError::TooSoon)), "not open yet");

        let mut part = std::fs::File::create(working_file(&old, "idmpart")).unwrap();
        let mut journal = std::fs::File::create(working_file(&old, "idmjrn")).unwrap();
        part.write_all(b"one ").unwrap();
        place.opened();
        place.rename(&new).unwrap();
        part.write_all(b"two").unwrap();
        journal.write_all(b"kept").unwrap();

        assert!(!working_file(&old, "idmpart").exists() && !working_file(&old, "idmjrn").exists());
        assert_eq!(std::fs::read(working_file(&new, "idmpart")).unwrap(), b"one two");
        assert_eq!(std::fs::read(working_file(&new, "idmjrn")).unwrap(), b"kept");
        // Begun again, under the name it was given and not the first one.
        assert_eq!(place.begin(old.clone()), new);

        assert_eq!(place.finish(&old, |_, _| io::Result::Ok(())).unwrap(), new);
        assert!(matches!(place.rename(&old), Err(RenameError::TooLate)));
    }

    #[test]
    fn a_file_saved_under_the_name_in_the_meantime_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.pdf");
        std::fs::write(&path, b"somebody else's").unwrap();
        // And the next name is what another download is going to be called.
        std::fs::write(dir.path().join("report (1).pdf.idmpart"), b"").unwrap();

        let finished = |place: Place| {
            place.begin(path.clone());
            std::fs::write(working_file(&path, "idmpart"), b"ours").unwrap();
            place.opened();
            place.finish(&path, |from, to| std::fs::rename(working_file(from, "idmpart"), to))
        };
        let ours = finished(Place::beside()).unwrap();
        assert_eq!(ours, dir.path().join("report (2).pdf"));
        assert_eq!(std::fs::read(&ours).unwrap(), b"ours");
        assert_eq!(std::fs::read(&path).unwrap(), b"somebody else's");

        // Asked for by name, as the command line does, it is the name it gets.
        assert_eq!(finished(Place::default()).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), b"ours");
    }

    #[test]
    fn a_rename_that_cannot_be_finished_is_not_begun() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("a.bin"), dir.path().join("b.bin"));
        std::fs::write(working_file(&old, "idmpart"), b"bytes").unwrap();
        std::fs::write(working_file(&old, "idmjrn"), b"journal").unwrap();
        // A folder in the way of the second one.
        std::fs::create_dir(working_file(&new, "idmjrn")).unwrap();
        std::fs::write(working_file(&new, "idmjrn").join("x"), b"").unwrap();

        assert!(move_working_files(&old, &new).is_err());
        assert_eq!(std::fs::read(working_file(&old, "idmpart")).unwrap(), b"bytes");
        assert!(!working_file(&new, "idmpart").exists());
        // Nothing on disk is nothing to move, which is not a failure.
        assert!(move_working_files(&dir.path().join("c"), &dir.path().join("d")).is_ok());
    }
}
