//! Unpacking a finished archive into a folder beside it.
//!
//! A zip is read in this process. A .rar or a .7z is read by a
//! library of Windows', in another process, and what comes out of it is held to
//! the same rules: see `archive_reader`.
//!
//! The counterpart to `archive`, which reads a zip's index over HTTP to show
//! somebody what is in it. This one has the whole file and does the real
//! work, so it uses the `zip` crate rather than a parser of our own: the
//! index is a hundred lines of bounds checks, and inflate is not.
//!
//! What is ours is everything around it, because an archive's contents are
//! chosen by whoever made the archive.
//!
//! # Every name in a zip is hostile
//!
//! A zip entry's name is free text. It can be `..\..\Startup\x.exe`, it can
//! be `C:\Windows\System32\x.dll`, it can be `\\server\share\x`, it can be
//! `x.exe.` — which Windows opens as `x.exe`, having quietly dropped the
//! dot — or `readme.txt:hidden.exe`, which writes an alternate data stream
//! on an NTFS volume. None of those is a file name, and every one of them
//! has been used.
//!
//! So [`safe_name`] builds the destination out of components it has
//! individually approved, and the result is checked against the destination
//! folder once more before anything is opened. An entry that does not
//! survive that is skipped and counted, never repaired into something
//! close to what it said: guessing at what a hostile name meant is how
//! these holes get reopened.
//!
//! # A zip can be much larger than it looks
//!
//! Forty-two kilobytes of zeroes deflates to about forty bytes. An archive
//! can therefore promise a terabyte from a small download, and the file
//! system will cheerfully try. Three caps rather than one: how many entries
//! there may be, how many bytes may be written in total, and how far the
//! archive may expand overall — because an archive that is genuinely four
//! gigabytes of text has a high ratio and is not an attack, and one that is
//! a few kilobytes claiming a terabyte is.
//!
//! # Nothing is ever deleted, and nothing fails the download
//!
//! The archive stays exactly where it was: unpacking it is not a reason to
//! remove it, and the person may want both. And a zip that could not be
//! unpacked is still a zip that downloaded correctly, so the outcome is
//! recorded and the download is delivered either way.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::volumes::{self, Joined, Set};

/// How many entries will be taken out of one archive.
pub const MOST_ENTRIES: usize = 20_000;

/// How many bytes will be written in total, from an archive of any size.
pub const MOST_UNPACKED_BYTES: u64 = 4 << 30;

/// And how many times its own size, for one so large that this is more.
///
/// An archive of ten gigabytes is not a trap when twelve come out of it, and
/// the ones that come in several parts are mostly that large.
const MOST_TIMES_ITS_SIZE: u64 = 4;

/// How much larger than the archive the contents may be, in total.
///
/// Generous: text and logs really do compress by a hundred to one, and a
/// cap that refused those would be a cap that mostly refuses honest
/// archives. The number that stops a bomb is the byte cap above; this one
/// stops the small-archive case, where the byte cap alone would still mean
/// writing four gigabytes from a two-kilobyte file.
pub const MOST_EXPANSION: u64 = 500;

/// How long one component of a name may be.
pub const LONGEST_COMPONENT: usize = 200;

/// What happened to the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unpacked {
    Into {
        folder: PathBuf,
        /// How many entries were written.
        files: usize,
        /// How many were refused — a hostile name, a symlink, a cap.
        skipped: usize,
    },
    /// It was not unpacked, and why. Never fails the download.
    Not { why: String },
    /// One of several, and it is not the one that completes them.
    OneOfSeveral,
}

impl Unpacked {
    /// What to tell somebody, when it is not simply that it worked.
    pub fn note(&self) -> Option<String> {
        match self {
            Self::Into { skipped: 0, .. } => None,
            Self::Into { files, skipped, .. } => Some(format!(
                "Unpacked, except for {skipped} of {} that could not be written safely.",
                files + skipped
            )),
            Self::Not { why } => Some(format!("Not unpacked: {why}.")),
            // Still true once they have been.
            Self::OneOfSeveral => Some(
                "One part of an archive, unpacked with the others once they are all here.".into(),
            ),
        }
    }
}

/// Whether this is a file worth offering to unpack.
///
/// Extension only. Sniffing the first bytes would be a better test of what
/// the file *is*, and a worse test of what the user expects: somebody who
/// renamed something to `.bin` did not want it unpacked, and a `.docx` is a
/// zip that nobody means to explode into a folder.
pub fn can_be_unpacked(file: &Path) -> bool {
    has_extension(file, &["zip", "rar", "7z"])
        || file.file_name().and_then(|name| name.to_str()).is_some_and(volumes::is_a_part)
}

fn has_extension(file: &Path, any: &[&str]) -> bool {
    file.extension()
        .and_then(|part| part.to_str())
        .is_some_and(|ext| any.iter().any(|one| ext.eq_ignore_ascii_case(one)))
}

/// Turns an entry's stored name into a relative path, or refuses it.
///
/// Pure, and the piece that matters. See the module docs: the rule is that
/// a component is approved whole or the entry is dropped, never trimmed
/// into something acceptable.
pub fn safe_name(name: &str) -> Option<PathBuf> {
    // Zip says forward slashes; plenty of writers use backslashes anyway,
    // and on Windows both separate. Treated as the same so that a name
    // cannot smuggle a separator past the component check below.
    let name = name.replace('\\', "/");

    // `C:/x`, `//server/share`, `/etc/x` — all of them say where to write
    // rather than what to call it.
    if name.starts_with('/') || name.contains(':') {
        return None;
    }

    let mut path = PathBuf::new();
    let mut parts = 0;
    for part in name.split('/') {
        // A trailing empty part is the directory marker, and a doubled
        // slash is nothing at all.
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        if part.len() > LONGEST_COMPONENT {
            return None;
        }
        // Windows strips trailing dots and spaces when opening a file, so
        // `x.exe.` and `x.exe ` are both `x.exe` — which is how a name that
        // looked harmless becomes an executable.
        if part.ends_with('.') || part.ends_with(' ') || part.starts_with(' ') {
            return None;
        }
        // `readme.txt:hidden.exe` is caught above by the colon check, and
        // the rest of these cannot appear in a Windows file name at all.
        if part.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) {
            return None;
        }
        if is_reserved(part) {
            return None;
        }
        path.push(part);
        parts += 1;
    }

    (parts > 0).then_some(path)
}

/// Whether a component is one of the names Windows keeps for devices.
///
/// `CON`, `NUL`, `COM3` and the rest are devices whatever folder they are
/// written in, and whatever extension is put on them: `nul.txt` is still
/// the null device. Writing one does not land a file anywhere, so an
/// archive containing one is either broken or probing.
fn is_reserved(part: &str) -> bool {
    const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    if RESERVED.iter().any(|name| stem.eq_ignore_ascii_case(name)) {
        return true;
    }
    // COM1..COM9, LPT1..LPT9 — and COM0/LPT0, which Windows also reserves.
    for prefix in ["COM", "LPT"] {
        if stem.len() == prefix.len() + 1
            && stem[..prefix.len()].eq_ignore_ascii_case(prefix)
            && stem.as_bytes()[prefix.len()].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

/// An archive, in one file or in several.
struct Source {
    files: Vec<PathBuf>,
    /// What the folder is called.
    stem: String,
    size: u64,
    stop: Stop,
}

/// Raised once nobody is waiting for an archive any more.
///
/// A thread cannot be stopped from outside. One left going after its download
/// was cancelled would fill a folder with the contents of a file that had
/// just been thrown away.
#[derive(Debug, Clone, Default)]
struct Stop(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Stop {
    fn is_raised(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Raises it on the way out, however that comes about.
struct StopWhenDropped(Stop);

impl Drop for StopWhenDropped {
    fn drop(&mut self) {
        self.0.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Source {
    fn folder(&self) -> Option<PathBuf> {
        folder_for(self.files.first()?.parent()?, &self.stem)
    }
}

/// The folder an archive is unpacked into: its own name, beside it.
///
/// Numbered rather than merged if something is already there. Unpacking
/// twice into one folder would silently overwrite whatever the first one
/// left, and the two archives need not be the same archive.
fn folder_for(parent: &Path, stem: &str) -> Option<PathBuf> {
    let first = parent.join(stem);
    if !first.exists() {
        return Some(first);
    }
    (2..100).map(|n| parent.join(format!("{stem} ({n})"))).find(|candidate| !candidate.exists())
}

/// Unpacks an archive into a new folder beside it.
///
/// On a blocking thread, because inflate is real CPU work and a four-
/// gigabyte archive would otherwise hold an async worker for the duration.
pub async fn unpack(archive: &Path) -> Unpacked {
    let archive = archive.to_path_buf();
    let stop = Stop::default();
    let _waiting = StopWhenDropped(stop.clone());
    match tokio::task::spawn_blocking(move || unpack_now(&archive, stop)).await {
        Ok(outcome) => outcome,
        Err(error) => Unpacked::Not { why: error.to_string() },
    }
}

fn unpack_now(archive: &Path, stop: Stop) -> Unpacked {
    if let Some(set) = volumes::of(archive) {
        return unpack_set(&set, stop);
    }
    let source = Source {
        files: vec![archive.to_path_buf()],
        stem: archive.file_stem().unwrap_or_default().to_string_lossy().into_owned(),
        size: std::fs::metadata(archive).map(|about| about.len()).unwrap_or(0),
        stop,
    };
    if has_extension(archive, &["zip"]) { unpack_zip(&source) } else { unpack_by_reader(&source) }
}

/// Unpacks an archive that came in several files, if they are all here.
///
/// Asked as each one finishes, so all but the last time they are not.
fn unpack_set(set: &Set, stop: Stop) -> Unpacked {
    if !set.complete || !set.is_mine() {
        return Unpacked::OneOfSeveral;
    }
    let source = Source { files: set.files.clone(), stem: set.stem.clone(), size: set.len(), stop };
    let outcome = if set.is_zip { unpack_zip(&source) } else { unpack_by_reader(&source) };
    match outcome {
        Unpacked::Not { .. } if set.may_be_short() => Unpacked::OneOfSeveral,
        outcome => outcome,
    }
}

fn unpack_zip(source: &Source) -> Unpacked {
    let file = match Joined::open(&source.files) {
        Ok(file) => file,
        Err(error) => return Unpacked::Not { why: error.to_string() },
    };

    let mut zip = match zip::ZipArchive::new(std::io::BufReader::new(file)) {
        Ok(zip) => zip,
        Err(error) => return Unpacked::Not { why: format!("it could not be read: {error}") },
    };

    // Before anything is written: a bomb should be refused on what it says
    // about itself, not discovered four gigabytes in.
    //
    // `by_index_data` rather than `by_index_raw`: the sizes are in the
    // central directory, which `ZipArchive::new` has already read, and the
    // raw accessor parses each entry's *local* header and seeks the reader
    // to it. That is a seek and a read per entry — up to twenty thousand of
    // them, each throwing away the buffer's window — to learn a number that
    // is already in memory.
    let mut promised: u64 = 0;
    for index in 0..zip.len() {
        if let Ok(entry) = zip.by_index_data(index) {
            promised = promised.saturating_add(entry.size());
        }
    }
    let mut into = match Filling::begin(source, zip.len(), promised) {
        Ok(into) => into,
        Err(why) => return Unpacked::Not { why },
    };
    for index in 0..zip.len() {
        if into.stop.is_raised() {
            return into.thrown_away();
        }
        let Ok(mut entry) = zip.by_index(index) else {
            into.skipped += 1;
            continue;
        };
        let kind = if entry.is_symlink() {
            Entry::Other
        } else if entry.is_dir() {
            Entry::Folder
        } else {
            Entry::File
        };
        // A name that is not even valid text is one nobody meant.
        let name = entry.name().map(|name| name.into_owned()).unwrap_or_default();
        into.take(&name, kind, &mut entry);
    }
    if into.stop.is_raised() { into.thrown_away() } else { into.done() }
}

/// How much may come out of an archive of this size.
fn most_from(packed: u64) -> u64 {
    MOST_UNPACKED_BYTES.max(packed.saturating_mul(MOST_TIMES_ITS_SIZE))
}

/// Why an archive is not to be unpacked at all, going by what it promises.
fn too_much(entries: usize, promised: u64, packed: u64) -> Option<String> {
    if entries > MOST_ENTRIES {
        return Some(format!("it holds more than {MOST_ENTRIES} entries"));
    }
    let most = most_from(packed);
    if promised > most {
        return Some(format!(
            "it would unpack to {:.1} GB, and this stops at {} GB",
            promised as f64 / f64::from(1 << 30),
            most >> 30
        ));
    }
    if packed > 0 && promised / packed > MOST_EXPANSION {
        return Some(format!("it claims to expand more than {MOST_EXPANSION} times over"));
    }
    None
}

/// Makes the folder an archive goes into, and says what it is really called.
///
/// Resolved once, and every destination is checked against that rather than
/// against the path as written: a folder reached through a junction is a
/// different string and the same place.
fn make_folder(source: &Source) -> Result<(PathBuf, PathBuf), String> {
    let folder = source.folder().ok_or("there was nowhere to put it")?;
    std::fs::create_dir_all(&folder)
        .map_err(|error| format!("could not make {}: {error}", folder.display()))?;
    let root = std::fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
    Ok((folder, root))
}

/// What an archive says an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    File,
    Folder,
    /// A link or a device. A link in an archive is a path pointing wherever
    /// it likes, and following one would undo every check here.
    Other,
}

/// The folder being filled, and what has gone into it.
///
/// One for every kind of archive, because the guards are the substance here
/// and a format that arrived later must not arrive with a second copy of
/// them.
struct Filling {
    folder: PathBuf,
    /// The same folder as the file system calls it.
    root: PathBuf,
    /// Parent folder as written, to the same folder as the file system calls
    /// it. Nearly every entry shares a parent with the one before, and
    /// canonicalising is an open-and-resolve each time.
    settled: HashMap<PathBuf, PathBuf>,
    /// Allocated once rather than per entry: a fresh 64 KiB vector for each
    /// of twenty thousand entries is a gigabyte of zero-filling to no end.
    buffer: Vec<u8>,
    most: u64,
    written: u64,
    files: usize,
    skipped: usize,
    stop: Stop,
}

impl Filling {
    /// Makes the folder, unless there is a reason not to begin.
    fn begin(source: &Source, entries: usize, promised: u64) -> Result<Self, String> {
        if let Some(why) = too_much(entries, promised, source.size) {
            return Err(why);
        }
        // Better none of it than what fits, with every file after that
        // called unsafe and the disk full.
        let free = source
            .files
            .first()
            .and_then(|file| file.parent())
            .and_then(|folder| idm_core::win::volume::free_space(folder).ok());
        if free.is_some_and(|free| promised > free) {
            return Err(format!(
                "it needs {:.1} GB, and there is not that much free on the disk",
                promised as f64 / f64::from(1 << 30)
            ));
        }
        let (folder, root) = make_folder(source)?;
        Ok(Self {
            folder,
            root,
            settled: HashMap::new(),
            buffer: vec![0u8; 64 << 10],
            most: most_from(source.size),
            written: 0,
            files: 0,
            skipped: 0,
            stop: source.stop.clone(),
        })
    }

    /// Takes one entry out, or refuses it and counts it.
    fn take(&mut self, name: &str, kind: Entry, body: &mut impl Read) {
        if self.try_take(name, kind, body).is_none() {
            self.skipped += 1;
        }
    }

    fn try_take(&mut self, name: &str, kind: Entry, body: &mut impl Read) -> Option<()> {
        if kind == Entry::Other {
            return None;
        }
        // The archive's own top, which some writers list. It is here already.
        if kind == Entry::Folder && matches!(name.trim_end_matches('/'), "" | ".") {
            return Some(());
        }
        let destination = self.folder.join(safe_name(name)?);
        if kind == Entry::Folder {
            return std::fs::create_dir_all(&destination).ok();
        }

        let parent = destination.parent()?;
        std::fs::create_dir_all(parent).ok()?;
        // The belt to `safe_name`'s braces. `safe_name` already refuses
        // everything that could climb; this proves it on the path that was
        // actually built, after the file system has had its say about short
        // names, junctions and the rest.
        let real = match self.settled.get(parent) {
            Some(known) => known.clone(),
            None => {
                let found = std::fs::canonicalize(parent).ok()?;
                self.settled.insert(parent.to_path_buf(), found.clone());
                found
            }
        };
        if !real.starts_with(&self.root) {
            return None;
        }

        let room = self.most.saturating_sub(self.written);
        match write_entry(body, &destination, &mut self.buffer, room, &self.stop) {
            Ok(bytes) => self.written += bytes,
            Err(_) => {
                // Half of it, or not what the archive says it should be.
                let _ = std::fs::remove_file(&destination);
                return None;
            }
        }
        self.files += 1;
        Some(())
    }

    /// Leaves nothing behind. The folder was new when this began, so all that
    /// is in it came out of the archive.
    fn thrown_away(self) -> Unpacked {
        if let Err(error) = std::fs::remove_dir_all(&self.folder) {
            tracing::warn!(%error, "could not remove a half unpacked folder");
        }
        Unpacked::Not { why: "the download was cancelled".into() }
    }

    fn done(self) -> Unpacked {
        Unpacked::Into { folder: self.folder, files: self.files, skipped: self.skipped }
    }
}

/// The program asked to read an archive: this one, unless a test says.
pub static READER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Unpacks a .rar or a .7z.
///
/// Another process does the reading and nothing else: see `archive_reader`.
/// Every entry it hands over is judged here, by the same rules as a zip's.
fn unpack_by_reader(source: &Source) -> Unpacked {
    use crate::archive_reader::{Incoming, Next};

    let refuse = |why: String| Unpacked::Not { why };
    let program = match READER.get().cloned().map_or_else(std::env::current_exe, Ok) {
        Ok(program) => program,
        Err(error) => return refuse(error.to_string()),
    };
    let Some(first) = source.files.first() else { return Unpacked::OneOfSeveral };
    let mut child = match crate::archive_reader::command(&program, first).spawn() {
        Ok(child) => child,
        Err(error) => return refuse(format!("it could not be opened: {error}")),
    };
    let stdout = child.stdout.take().expect("stdout was piped");
    let outcome = take_all(source, std::io::BufReader::with_capacity(256 << 10, stdout));
    // Finished with, however it went. One that has already ended does not
    // mind being told to.
    let _ = child.kill();
    let _ = child.wait();
    return outcome.unwrap_or_else(refuse);

    fn take_all(source: &Source, from: impl Read) -> Result<Unpacked, String> {
        let mut incoming = Incoming::open(from)?;
        let entries = usize::try_from(incoming.entries).unwrap_or(usize::MAX);
        let mut into = Filling::begin(source, entries, incoming.promised)?;
        let why = loop {
            if into.stop.is_raised() {
                return Ok(into.thrown_away());
            }
            match incoming.advance() {
                Next::File(name) => {
                    let mut body = incoming.body();
                    into.take(&name, Entry::File, &mut body);
                    body.skip();
                }
                Next::Folder(name) => into.take(&name, Entry::Folder, &mut std::io::empty()),
                Next::Other => into.skipped += 1,
                Next::End => return Ok(into.done()),
                Next::Broken(why) => break why,
            }
        };
        if into.files == 0 {
            // Made a moment ago, and only removed if it is still empty.
            let _ = std::fs::remove_dir(&into.folder);
            return Err(why);
        }
        Err(format!("only part of it came out, {} files, because {why}", into.files))
    }
}

/// Writes one entry, stopping if there would be more than `room` of it.
///
/// Copied by hand rather than with `std::io::copy` so the total is checked
/// while the bytes arrive: an entry that *states* a small size and then
/// produces a terabyte is the oldest trick in this format, and a size read
/// from the archive is a claim by the archive.
fn write_entry(
    entry: &mut impl Read,
    destination: &Path,
    buffer: &mut [u8],
    room: u64,
    stop: &Stop,
) -> Result<u64, std::io::Error> {
    use std::io::Write;

    let mut out = std::io::BufWriter::new(std::fs::File::create(destination)?);
    let mut written = 0u64;
    loop {
        let read = entry.read(buffer)?;
        if read == 0 {
            break;
        }
        written += read as u64;
        if written > room {
            return Err(std::io::Error::other("over the unpacking limit"));
        }
        if stop.is_raised() {
            return Err(std::io::Error::other("no longer wanted"));
        }
        out.write_all(&buffer[..read])?;
    }
    out.flush()?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_name_comes_through() {
        assert_eq!(safe_name("readme.txt"), Some(PathBuf::from("readme.txt")));
        assert_eq!(safe_name("docs/readme.txt"), Some(PathBuf::from("docs/readme.txt")));
        assert_eq!(safe_name("./docs//readme.txt"), Some(PathBuf::from("docs/readme.txt")));
    }

    #[test]
    fn a_name_that_climbs_is_refused() {
        // The classic. `..\..\Startup\x.exe` in a zip opened by a program
        // that joins names onto a folder writes to the Startup folder.
        assert_eq!(safe_name("../x.exe"), None);
        assert_eq!(safe_name(r"..\..\Startup\x.exe"), None);
        assert_eq!(safe_name("docs/../../x"), None);
    }

    #[test]
    fn an_absolute_name_is_refused() {
        assert_eq!(safe_name("/etc/passwd"), None);
        assert_eq!(safe_name(r"C:\Windows\System32\x.dll"), None);
        assert_eq!(safe_name(r"\\server\share\x"), None);
    }

    #[test]
    fn an_alternate_data_stream_is_refused() {
        // `readme.txt:hidden.exe` writes a stream on the file rather than a
        // file, which nothing shows and plenty will run.
        assert_eq!(safe_name("readme.txt:hidden.exe"), None);
    }

    #[test]
    fn a_trailing_dot_or_space_is_refused() {
        // Windows drops both when opening, so these are `x.exe` wearing a
        // disguise that only the check sees through.
        assert_eq!(safe_name("x.exe."), None);
        assert_eq!(safe_name("x.exe "), None);
        assert_eq!(safe_name(" x.exe"), None);
    }

    #[test]
    fn a_device_name_is_refused() {
        for name in ["CON", "nul", "NUL.txt", "com1", "LPT9.dat", "aux", "prn"] {
            assert_eq!(safe_name(name), None, "{name} is a device");
        }
        // And names that merely start the same way are not devices.
        for name in ["console.log", "communicate.txt", "nulls.bin", "com10.txt"] {
            assert!(safe_name(name).is_some(), "{name} is an ordinary file");
        }
    }

    #[test]
    fn a_name_with_nothing_left_is_refused() {
        assert_eq!(safe_name(""), None);
        assert_eq!(safe_name("/"), None);
        assert_eq!(safe_name("."), None);
        // A trailing slash is how a zip marks a directory entry, so this
        // one is a name and not nothing.
        assert_eq!(safe_name("docs/"), Some(PathBuf::from("docs")));
    }

    #[test]
    fn a_very_long_component_is_refused() {
        let long = "x".repeat(LONGEST_COMPONENT + 1);
        assert_eq!(safe_name(&long), None);
        assert!(safe_name(&"x".repeat(LONGEST_COMPONENT)).is_some());
    }

    #[test]
    fn the_folder_is_named_after_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(folder_for(dir.path(), "pack"), Some(dir.path().join("pack")));
    }

    #[test]
    fn a_folder_already_there_is_not_unpacked_into() {
        // Two archives of the same name are not the same archive, and the
        // second one quietly overwriting the first is the worst outcome.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("pack")).unwrap();
        assert_eq!(folder_for(dir.path(), "pack"), Some(dir.path().join("pack (2)")));
    }

    #[test]
    fn a_large_archive_may_hold_more_than_a_small_one() {
        const GB: u64 = 1 << 30;
        assert!(too_much(1, 9 * GB, 8 * GB).is_none());
        assert!(too_much(1, 3 * GB, GB).is_none());
        assert!(too_much(1, 5 * GB, GB / 2).unwrap().contains("stops at 4 GB"));
        assert!(too_much(1, 33 * GB, 8 * GB).unwrap().contains("stops at 32 GB"));
    }

    #[test]
    fn only_a_zip_is_offered() {
        assert!(can_be_unpacked(Path::new("x.zip")));
        assert!(can_be_unpacked(Path::new("X.ZIP")));
        assert!(can_be_unpacked(Path::new("x.r07")));
        assert!(can_be_unpacked(Path::new("x.7z.002")));
        assert!(!can_be_unpacked(Path::new("x.docx")));
        assert!(!can_be_unpacked(Path::new("x.bin")));
        assert!(!can_be_unpacked(Path::new("x")));
    }
}
