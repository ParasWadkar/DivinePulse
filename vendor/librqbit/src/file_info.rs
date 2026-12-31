use std::path::PathBuf;

use buffers::ByteBufOwned;
use librqbit_core::torrent_metainfo::{FileDetailsAttrs, ValidatedTorrentMetaV1Info};

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub relative_filename: PathBuf,
    pub offset_in_torrent: u64,
    pub piece_range: std::ops::Range<u32>,
    pub attrs: FileDetailsAttrs,
    pub len: u64,
}

// Iterate file pieces in the following order: first, last, everything else from start to end.
fn iter_piece_priorities(range: std::ops::Range<usize>) -> impl Iterator<Item = usize> {
    // First and last of each file first, then the rest of pieces in that file.
    let r = range;
    use std::iter::once;

    let first = once(r.start);
    let last = once(r.start + r.len().overflowing_sub(1).0); // it's ok if it repeats, doesn't matter
    let mid = r.clone().skip(1).take(r.len().overflowing_sub(2).0);

    // The take(r.len()) is to not yield start/end pieces in case of 0 and 1 lengths.
    first.chain(last).chain(mid).take(r.len())
}

impl FileInfo {
    pub fn piece_range_usize(&self) -> std::ops::Range<usize> {
        self.piece_range.start as usize..self.piece_range.end as usize
    }

    pub fn iter_piece_priorities(&self) -> impl Iterator<Item = usize> {
        iter_piece_priorities(self.piece_range_usize())
    }
}

/// DivinePulse: what each file of a torrent is called on this machine, inside
/// the folder it goes in, in the torrent's own order.
///
/// A name in a torrent is anything its maker liked. On Windows `Who?.mkv`
/// cannot be opened, which failed the whole torrent; `Part 1: Dawn.mkv` puts
/// everything in a hidden stream of an empty file; `C:x.exe` is not in the
/// folder at all; and `a.txt` beside `A.TXT` is one file for two.
pub fn local_names(info: &ValidatedTorrentMetaV1Info<ByteBufOwned>) -> Vec<PathBuf> {
    let mut taken = std::collections::HashSet::new();
    info.iter_file_details()
        .map(|file| {
            let bits: Vec<String> =
                file.filename.iter_components().map(|bit| local_name(&bit)).collect();
            let path: PathBuf = bits.iter().collect();
            // Never written, and allowed to share a name.
            if file.attrs().padding {
                return path;
            }
            let (last, folders) = bits.split_last().expect("validated: it has a name");
            let mut path = path;
            let mut count = 2;
            while !taken.insert(path.to_string_lossy().to_lowercase()) {
                let (stem, extension) = match last.rsplit_once('.') {
                    Some((stem, extension)) => (stem, format!(".{extension}")),
                    None => (last.as_str(), String::new()),
                };
                path = folders.iter().collect();
                path.push(format!("{stem} ({count}){extension}"));
                count += 1;
            }
            path
        })
        .collect()
}

/// One part of a path, as Windows can hold it and as what it says it is.
///
/// The same rules as the app has for the name of any other download, since
/// the two have to agree on what a torrent of one file is called.
fn local_name(bit: &str) -> String {
    const LONGEST: usize = 235;
    let units = |text: &str| text.encode_utf16().count();
    let plain: String = bit
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Dropped by Windows when it opens a file, so a name of its own to us
    // would be another file's to it.
    let mut plain = plain.trim().trim_end_matches(['.', ' ']).to_owned();
    if units(&plain) > LONGEST {
        let (stem, extension) = match plain.rsplit_once('.') {
            Some((stem, extension)) if units(extension) <= 16 => (stem, format!(".{extension}")),
            _ => (plain.as_str(), String::new()),
        };
        let mut left = LONGEST - units(&extension);
        let kept: String = stem
            .chars()
            .take_while(|c| {
                let fits = c.len_utf16() <= left;
                left = left.saturating_sub(c.len_utf16());
                fits
            })
            .collect();
        plain = format!("{}{extension}", kept.trim_end_matches(['.', ' ']));
    }
    let stem = plain.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |of: &str| {
        stem.strip_prefix(of).is_some_and(|n| n.len() == 1 && n != "0" && n.parse::<u8>().is_ok())
    };
    let device = matches!(stem.as_str(), "" | "CON" | "PRN" | "AUX" | "NUL");
    if device || numbered("COM") || numbered("LPT") {
        plain.insert(0, '_');
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::{iter_piece_priorities, local_name};

    #[test]
    fn test_local_name() {
        for (theirs, ours) in [
            ("film.mkv", "film.mkv"),
            ("Who?.mkv", "Who_.mkv"),
            ("Part 1: Dawn.mkv", "Part 1_ Dawn.mkv"),
            ("C:", "C_"),
            ("Extras. ", "Extras"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            ("common", "common"),
            (".", "_"),
            ("", "_"),
        ] {
            assert_eq!(local_name(theirs), ours, "{theirs:?}");
        }
        let long = local_name(&format!("{}.mkv", "x".repeat(300)));
        assert!(long.len() == 235 && long.ends_with(".mkv"));
    }

    #[test]
    fn test_iter_piece_priorities() {
        let it = |r: std::ops::Range<usize>| -> Vec<usize> { iter_piece_priorities(r).collect() };
        assert_eq!(it(0..0), Vec::<usize>::new());

        assert_eq!(it(0..1), vec![0]);
        assert_eq!(it(0..2), vec![0, 1]);
        assert_eq!(it(0..3), vec![0, 2, 1]);
        assert_eq!(it(0..4), vec![0, 3, 1, 2]);
    }
}
