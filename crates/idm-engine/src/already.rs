//! Whether a file being asked for is one this machine already has.
//!
//! A browser that hands its old downloads over again, a link clicked twice, a
//! fresh link to a file fetched last week: each used to fetch the whole thing
//! and save it beside the first as `name (1)`. So the question is put before
//! anything is fetched, and the download stands in the list until it has an
//! answer.
//!
//! Two things say it is the same file. The same address, unless the size says
//! it has changed since. Or the same name and the same size: a signed link is
//! different every time it is given out, and the file behind it is not. The
//! name is compared without the counter a second copy was given.
//!
//! Finished downloads are looked through first, whether or not their files
//! are still there: something unpacked and thrown away was still downloaded.
//! Then the folders downloads go to, for what a browser fetched by itself.

use std::path::{Path, PathBuf};

use idm_ipc::AlreadyHave;
use idm_store::{Store, StoredJob};

/// Marks a stored download as standing on this question, in the column that
/// otherwise says why one failed.
pub const CODE: &str = "download.already";

/// What is being asked for.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub url: String,
    pub name: String,
    /// A torrent's info hash, where the address carries one.
    pub hash: Option<String>,
    /// Whether the address leads to one file, saved under this name with this
    /// many bytes. Not so of a torrent, a stream or the page a video is on:
    /// what those become has another name and another size, so only the
    /// address can be compared.
    pub one_file: bool,
}

/// Something that may be it. Only its size is still in question.
#[derive(Debug, Clone)]
pub struct Candidate {
    have: AlreadyHave,
    size: Option<u64>,
    same_address: bool,
}

/// A name without its case or the ` (1)` given to a second copy.
fn bare(name: &str) -> String {
    let name = name.to_lowercase();
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name.as_str(), None),
    };
    let stem = stem
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(before, count)| {
            !before.is_empty() && !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())
        })
        .map_or(stem, |(before, _)| before);
    match extension {
        Some(extension) => format!("{stem}.{extension}"),
        None => stem.to_owned(),
    }
}

/// Everything it could be, most recent first. Reads the disk.
pub fn candidates(store: Option<&Store>, folders: &[PathBuf], wanted: &Wanted) -> Vec<Candidate> {
    let mut found = Vec::new();
    let name = bare(&wanted.name);

    if let Some(store) = store {
        let rows = store.finished_downloads(&wanted.url, wanted.hash.as_deref(), |theirs| {
            wanted.one_file && bare(theirs) == name
        });
        match rows {
            Ok(rows) => found.extend(rows.into_iter().map(|row| from_history(&row, wanted))),
            Err(error) => tracing::warn!(%error, "could not look for an earlier download"),
        }
    }

    if wanted.one_file {
        let mut looked: Vec<&Path> = Vec::new();
        for folder in folders {
            if !looked.contains(&folder.as_path()) {
                looked.push(folder);
                found.extend(on_disk(folder, &name));
            }
        }
    }
    found
}

fn from_history(row: &StoredJob, wanted: &Wanted) -> Candidate {
    let path = Path::new(&row.output_dir).join(&row.filename);
    let same_hash = wanted.hash.is_some() && row.torrent_hash == wanted.hash;
    Candidate {
        have: AlreadyHave {
            when_ms: row.finished_at_ms.unwrap_or(row.updated_at_ms),
            there: path.exists(),
            path: path.display().to_string(),
            downloaded: true,
        },
        size: row.total.filter(|total| *total > 0),
        same_address: row.url == wanted.url || same_hash,
    }
}

fn on_disk(folder: &Path, name: &str) -> Vec<Candidate> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(|theirs| bare(theirs) == name))
        .filter_map(|entry| {
            let about = entry.metadata().ok().filter(|about| about.is_file())?;
            let changed = about.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some(Candidate {
                have: AlreadyHave {
                    when_ms: changed.as_millis() as u64,
                    there: true,
                    path: entry.path().display().to_string(),
                    downloaded: false,
                },
                size: Some(about.len()).filter(|size| *size > 0),
                same_address: false,
            })
        })
        .collect()
}

/// Which of them it is, given the size of what is being asked for.
///
/// One that is still on the disk is preferred to one that is not: it is the
/// one there is something to show for.
pub fn choose(found: Vec<Candidate>, size: Option<u64>) -> Option<AlreadyHave> {
    let mut same = found
        .into_iter()
        .filter(|candidate| match (candidate.size, size) {
            (Some(theirs), Some(ours)) => theirs == ours,
            // Nothing to tell a new version by, so the address has to do. A
            // name alone does not: half the web is called setup.exe.
            _ => candidate.same_address,
        })
        .map(|candidate| candidate.have)
        .collect::<Vec<_>>();
    let best = same.iter().position(|have| have.there).unwrap_or(0);
    (!same.is_empty()).then(|| same.swap_remove(best))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(url: &str, name: &str) -> Wanted {
        Wanted { url: url.into(), name: name.into(), hash: None, one_file: true }
    }

    fn finished(store: &Store, url: &str, name: &str, dir: &Path, size: u64) -> i64 {
        let job = idm_store::NewJob {
            url: url.into(),
            filename: name.into(),
            output_dir: dir.display().to_string(),
            total: Some(size),
            ..Default::default()
        };
        let id = store.add_job(&job).unwrap();
        store.set_job_state(id, idm_store::JobState::Completed, None).unwrap();
        id
    }

    #[test]
    fn a_second_copys_counter_is_not_part_of_the_name() {
        assert_eq!(bare("Setup (1).EXE"), "setup.exe");
        assert_eq!(bare("setup.exe"), "setup.exe");
        assert_eq!(bare("Notes (12)"), "notes");
        // A year, a version and an empty pair are somebody's own.
        assert_eq!(bare("film (final).mkv"), "film (final).mkv");
        assert_eq!(bare("film ().mkv"), "film ().mkv");
        assert_eq!(bare(" (1).zip"), " (1).zip");
        assert_eq!(bare("(1).zip"), "(1).zip");
        assert_eq!(bare(".gitignore"), ".gitignore");
    }

    #[test]
    fn a_new_link_to_the_same_file_is_known_by_name_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        finished(&store, "https://a.example/x?v=1", "Game (1).rar", dir.path(), 500);

        let asked = wanted("https://b.example/y?v=2", "game.rar");
        let found = candidates(Some(&store), &[], &asked);
        let have = choose(found.clone(), Some(500)).expect("the same file");
        assert!(have.downloaded);
        assert!(!have.there, "it was unpacked and thrown away, and still counts");
        assert_eq!(choose(found.clone(), Some(501)), None, "another file of that name");
        assert_eq!(choose(found, None), None, "a name alone is not enough");
    }

    #[test]
    fn the_same_address_is_enough_until_the_size_says_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        finished(&store, "https://a.example/latest", "app.exe", dir.path(), 500);

        let found = candidates(Some(&store), &[], &wanted("https://a.example/latest", "other.exe"));
        assert!(choose(found.clone(), None).is_some());
        assert!(choose(found.clone(), Some(500)).is_some());
        assert_eq!(choose(found, Some(700)), None, "a new version has come out");
    }

    #[test]
    fn only_what_finished_was_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        let id = finished(&store, "https://a.example/x.zip", "x.zip", dir.path(), 500);
        store.set_job_state(id, idm_store::JobState::Failed, None).unwrap();
        let asked = wanted("https://a.example/x.zip", "x.zip");
        assert!(candidates(Some(&store), &[], &asked).is_empty());
    }

    #[test]
    fn a_file_the_browser_fetched_by_itself_is_found_where_it_put_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Python.exe"), [1u8; 64]).unwrap();
        std::fs::write(dir.path().join("python.exe.idmpart"), [1u8; 64]).unwrap();
        std::fs::create_dir(dir.path().join("python (1).exe")).unwrap();
        // The same folder twice, as it is when nothing is sorted.
        let folders = [dir.path().to_path_buf(), dir.path().to_path_buf()];

        let found = candidates(None, &folders, &wanted("https://a.example/p", "python (2).exe"));
        assert_eq!(found.len(), 1);
        let have = choose(found.clone(), Some(64)).expect("the same file");
        assert!(have.there && !have.downloaded);
        assert_eq!(choose(found, Some(65)), None);
    }

    #[test]
    fn the_copy_that_is_still_there_is_the_one_to_show() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        finished(&store, "https://a.example/x.zip", "x.zip", &dir.path().join("gone"), 64);
        std::fs::write(dir.path().join("x.zip"), [1u8; 64]).unwrap();
        let folders = [dir.path().to_path_buf()];
        let asked = wanted("https://a.example/x.zip", "x.zip");
        let have = choose(candidates(Some(&store), &folders, &asked), Some(64)).unwrap();
        assert!(have.there);
    }

    #[test]
    fn a_torrent_is_known_by_its_hash_and_never_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::in_memory().unwrap();
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let id = finished(&store, "magnet:?xt=urn:btih:one", "Some Film", dir.path(), 500);
        store.set_torrent_hash(id, hash).unwrap();

        let mut asked = wanted("magnet:?xt=urn:btih:two&tr=x", "Some Film");
        asked.one_file = false;
        assert!(candidates(Some(&store), &[], &asked).is_empty());
        asked.hash = Some(hash.to_owned());
        assert!(choose(candidates(Some(&store), &[], &asked), None).is_some());
    }
}
