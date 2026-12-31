//! Archives that come in several files.
//!
//! None of the files is an archive by itself, and they finish downloading in
//! any order, so whichever turns out to be the last is the one to unpack them
//! all. Told by their names, which is how every program that makes or opens
//! them does it: `film.part1.rar`, `film.part2.rar`; the older `film.rar`,
//! `film.r00`, `film.r01`; and a plain cut, `film.7z.001`, `film.7z.002`.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

/// How a set numbers its files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Way {
    /// `.part1.rar`, however many zeroes there are in front.
    Part,
    /// `.rar`, then `.r00` to `.r99`, then `.s00`.
    Letters,
    /// `.001`, after the name of a whole archive.
    Cut,
}

/// The files of one archive that are here so far.
#[derive(Debug)]
pub struct Set {
    /// In order, from the first.
    pub files: Vec<PathBuf>,
    /// What the archive is called, without any of the endings.
    pub stem: String,
    pub is_zip: bool,
    /// Whether they are all here. Only a set that says so in so many words
    /// is known not to be; `true` is as far as anybody can tell.
    pub complete: bool,
    way: Way,
}

/// What a name says: the archive, the way it is numbered, and which it is.
///
/// Numbered from nothing, whichever way it is written.
fn read_name(name: &str) -> Option<(&str, Way, usize)> {
    let (rest, last) = name.rsplit_once('.')?;
    let number = |text: &str| {
        let digits =
            !text.is_empty() && text.len() <= 5 && text.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| text.parse::<usize>().ok()).flatten()
    };
    let last = last.to_ascii_lowercase();
    if last == "rar" {
        let part = rest.rsplit_once('.').and_then(|(stem, part)| {
            let part = part.to_ascii_lowercase();
            Some((stem, Way::Part, number(part.strip_prefix("part")?)?.checked_sub(1)?))
        });
        return Some(part.unwrap_or((rest, Way::Letters, 0)));
    }
    if last.len() != 3 {
        return None;
    }
    if let Some(cut) = number(&last) {
        let (_, kind) = rest.rsplit_once('.')?;
        let whole = ["7z", "zip", "rar"].iter().any(|one| kind.eq_ignore_ascii_case(one));
        return whole.then_some((rest, Way::Cut, cut.checked_sub(1)?));
    }
    let letter = *last.as_bytes().first()?;
    let count = number(last.get(1..)?)?;
    let hundreds = usize::from(letter.checked_sub(b'r')?);
    (letter <= b'z').then_some((rest, Way::Letters, 1 + hundreds * 100 + count))
}

/// Whether this name is one of several, going by nothing but the name.
///
/// A plain `.rar` is not, since it is nearly always all there is.
pub fn is_a_part(name: &str) -> bool {
    read_name(name).is_some_and(|(_, way, number)| way != Way::Letters || number > 0)
}

/// The archive `file` is part of, or nothing if it is one all by itself.
pub fn of(file: &Path) -> Option<Set> {
    let (stem, way, _) = read_name(file.file_name()?.to_str()?)?;
    let mut found = HashMap::new();
    for entry in std::fs::read_dir(file.parent()?).ok()?.flatten() {
        let name = entry.file_name();
        let Some((other, its_way, number)) = name.to_str().and_then(read_name) else { continue };
        if its_way == way
            && other.to_lowercase() == stem.to_lowercase()
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            // The one asked about, where two names are the same number.
            let path = entry.path();
            if path == file || !found.contains_key(&number) {
                found.insert(number, path);
            }
        }
    }
    let how_many = found.len();
    let files: Vec<PathBuf> = (0..how_many).map_while(|number| found.remove(&number)).collect();
    let no_gaps = files.len() == how_many;
    let more = no_gaps && way != Way::Cut && files.last().is_some_and(|last| says_more(last));
    if way == Way::Letters && how_many == 1 && files.len() == 1 && !more {
        return None;
    }

    let (stem, is_zip) = match (way, stem.rsplit_once('.')) {
        (Way::Cut, Some((stem, kind))) => (stem, kind.eq_ignore_ascii_case("zip")),
        _ => (stem, false),
    };
    Some(Set { stem: stem.to_owned(), is_zip, complete: no_gaps && !more, files, way })
}

impl Set {
    /// Whether a part may still be missing, now that opening it has failed.
    ///
    /// A plain cut has nothing in it that says which is the last. But they
    /// are all as long as each other, and what is left over is shorter.
    pub fn may_be_short(&self) -> bool {
        let length = |file: Option<&PathBuf>| {
            file.and_then(|file| std::fs::metadata(file).ok()).map_or(0, |about| about.len())
        };
        self.way == Way::Cut
            && (self.files.len() == 1 || length(self.files.last()) >= length(self.files.first()))
    }

    /// How large they are together.
    pub fn len(&self) -> u64 {
        self.files.iter().filter_map(|file| std::fs::metadata(file).ok()).map(|it| it.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Whether this is the first time anybody asks for exactly these files.
    ///
    /// Two of them can finish in the same moment, and each then finds the
    /// whole set there.
    pub fn is_mine(&self) -> bool {
        type Dated = (PathBuf, Option<SystemTime>);
        static TAKEN: Mutex<Vec<Vec<Dated>>> = Mutex::new(Vec::new());
        let these: Vec<_> = self
            .files
            .iter()
            .map(|file| {
                let changed = std::fs::metadata(file).and_then(|about| about.modified()).ok();
                (file.clone(), changed)
            })
            .collect();
        let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
        if taken.contains(&these) {
            return false;
        }
        // Only ever about what has just finished.
        if taken.len() >= 50 {
            taken.remove(0);
        }
        taken.push(these);
        true
    }
}

/// Whether a .rar ends by saying that it goes on in another file.
///
/// `false` also for one that does not say, as the oldest ones do not.
fn says_more(file: &Path) -> bool {
    let read = || -> io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(file)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(20)))?;
        let mut end = Vec::new();
        file.read_to_end(&mut end)?;
        Ok(end)
    };
    let Ok(end) = read() else { return false };
    // The current kind: a checksum, a length of three, "the end", and flags.
    if let [.., 3, 5, _, flags] = end[..] {
        return flags & 1 == 1;
    }
    // The older kind: a checksum of two bytes, "the end", flags, and a length
    // that takes in what the flags say comes after it.
    [7, 9, 11, 13, 20].into_iter().any(|length: usize| {
        end.len().checked_sub(length).is_some_and(|at| {
            let block = &end[at..];
            block[2] == 0x7B
                && usize::from(u16::from_le_bytes([block[5], block[6]])) == length
                && block[3] & 1 == 1
        })
    })
}

/// Several files, read as if they were one.
pub struct Joined {
    /// Each with where it begins.
    files: Vec<(u64, std::fs::File)>,
    length: u64,
    at: u64,
}

impl Joined {
    pub fn open(files: &[PathBuf]) -> io::Result<Self> {
        let mut length = 0;
        let files = files
            .iter()
            .map(|path| {
                let file = std::fs::File::open(path)?;
                let begins = length;
                length += file.metadata()?.len();
                Ok((begins, file))
            })
            .collect::<io::Result<_>>()?;
        Ok(Self { files, length, at: 0 })
    }
}

impl Read for Joined {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.length || buffer.is_empty() {
            return Ok(0);
        }
        let which = self.files.partition_point(|(begins, _)| *begins <= self.at) - 1;
        let ends = self.files.get(which + 1).map_or(self.length, |(begins, _)| *begins);
        let most = usize::try_from(ends - self.at).unwrap_or(usize::MAX).min(buffer.len());
        let (begins, file) = &mut self.files[which];
        file.seek(SeekFrom::Start(self.at - *begins))?;
        let read = file.read(&mut buffer[..most])?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Joined {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.length.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_says_which_part_it_is() {
        for (name, stem, number) in [
            ("film.part1.rar", "film", 0),
            ("film.PART012.RAR", "film", 11),
            ("film.r00", "film", 1),
            ("film.r99", "film", 100),
            ("film.s00", "film", 101),
            ("a.b.7z.001", "a.b.7z", 0),
            ("film.zip.010", "film.zip", 9),
        ] {
            let (its_stem, _, its_number) = read_name(name).unwrap();
            assert_eq!((its_stem, its_number), (stem, number), "{name}");
            assert!(name == "film.rar" || is_a_part(name), "{name}");
        }
        for name in
            ["film.rar", "report.001", "film.part0.rar", "x.7z.000", "a.zip", "a.rtf", "r00"]
        {
            assert!(!is_a_part(name), "{name}");
        }
    }

    #[test]
    fn a_set_is_what_is_there_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let put = |name: &str, body: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let second = put("Film.part2.rar", b"b");
        put("other.part1.rar", b"x");
        assert!(!of(&second).unwrap().complete, "the first is not here");
        let first = put("film.part1.rar", b"a");
        let set = of(&second).unwrap();
        assert!(set.complete);
        assert_eq!(set.files, [first, second]);
        assert!(set.is_mine());
        assert!(!of(&set.files[0]).unwrap().is_mine(), "once is enough");

        // The end of each kind of .rar, saying that there is another.
        put("film.part2.rar", &[9, 9, 9, 9, 9, 3, 5, 4, 1]);
        assert!(!of(&set.files[0]).unwrap().complete);
        put("film.part2.rar", &[9, 9, 9, 0x7B, 1, 0x40, 7, 0]);
        assert!(!of(&set.files[0]).unwrap().complete);
        put("film.part2.rar", &[9, 9, 9, 0x7B, 0, 0x40, 7, 0]);
        assert!(of(&set.files[0]).unwrap().complete);

        let alone = put("alone.rar", b"whole");
        assert!(of(&alone).is_none(), "all there is");
        let next = put("alone.r00", b"more");
        assert_eq!(of(&next).unwrap().files, [alone, next]);
    }

    #[test]
    fn several_files_read_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = ["abc", "", "de", "f"]
            .iter()
            .enumerate()
            .map(|(n, body)| {
                let path = dir.path().join(n.to_string());
                std::fs::write(&path, body).unwrap();
                path
            })
            .collect();
        let mut joined = Joined::open(&files).unwrap();
        let mut all = String::new();
        joined.read_to_string(&mut all).unwrap();
        assert_eq!(all, "abcdef");
        joined.seek(SeekFrom::End(-4)).unwrap();
        all.clear();
        joined.read_to_string(&mut all).unwrap();
        assert_eq!(all, "cdef");
    }
}
