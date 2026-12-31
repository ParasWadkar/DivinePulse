//! Reading a .rar or a .7z with the library Windows has for it.
//!
//! Windows 11 opens these in Explorer, with `archiveint.dll`: libarchive,
//! under another name, with its ordinary functions. Its `tar.exe` is the
//! same library behind a command line, and would have been less to write,
//! but it dies on any name with a letter the machine's old code page lacks.
//!
//! # In a process of its own
//!
//! This is C reading a file off the internet, and what a crafted one can do
//! to it is nobody's guess. So the program runs itself again to do it, with
//! [`ASKED`] for an argument, and only what comes back down the pipe is
//! believed -- which is to say judged, by `unpack`, name by name. If that
//! process falls over, an archive was not unpacked, and every download in
//! the other one carries on.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The argument that makes any of this project's programs a reader.
pub const ASKED: &str = "--read-archive";

const MAGIC: &[u8; 4] = b"DPA1";
const END: u8 = 0;
const FILE: u8 = 1;
const FOLDER: u8 = 2;
const OTHER: u8 = 3;
const BROKEN: u8 = 9;
/// In place of a chunk's length: the rest of this file could not be read.
const DAMAGED: u32 = u32::MAX;
const CHUNK: usize = 256 << 10;

/// Becomes the reader, if that is what this was started as.
///
/// First thing in every `main` that could be asked. `true` means it was, and
/// is done.
pub fn ran_as_reader() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|first| first != ASKED) {
        return false;
    }
    let Some(archive) = args.next().map(PathBuf::from) else { return true };
    let mut out = io::BufWriter::with_capacity(CHUNK, io::stdout().lock());
    if let Err(why) = send(&archive, &mut out) {
        let _ = out.write_all(&[BROKEN]);
        let _ = write_text(&mut out, &why);
    }
    let _ = out.flush();
    true
}

fn write_text(out: &mut impl Write, text: &str) -> io::Result<()> {
    out.write_all(&(text.len() as u32).to_le_bytes())?;
    out.write_all(text.as_bytes())
}

/// The other end: what the reader sends, as it arrives.
pub struct Incoming<R> {
    from: R,
    /// How many entries there are, and how many bytes they say they hold.
    pub entries: u64,
    pub promised: u64,
}

pub enum Next {
    File(String),
    Folder(String),
    Other,
    End,
    Broken(String),
}

impl<R: Read> Incoming<R> {
    pub fn open(mut from: R) -> Result<Self, String> {
        let mut magic = [0; 4];
        let started = from.read_exact(&mut magic).is_ok();
        if started && &magic == MAGIC {
            let mut read = || read_u64(&mut from).map_err(|error| error.to_string());
            let (entries, promised) = (read()?, read()?);
            return Ok(Self { from, entries, promised });
        }
        if started && magic[0] == BROKEN {
            let rest = (&magic[1..]).chain(from);
            return Err(read_text(rest).unwrap_or_else(|_| "it could not be read".into()));
        }
        Err("this version of Windows cannot open that kind of archive".into())
    }

    pub fn advance(&mut self) -> Next {
        let mut read = || -> io::Result<Next> {
            let mut kind = [0];
            self.from.read_exact(&mut kind)?;
            Ok(match kind[0] {
                END => Next::End,
                FILE => Next::File(read_text(&mut self.from)?),
                FOLDER => Next::Folder(read_text(&mut self.from)?),
                OTHER => Next::Other,
                BROKEN => Next::Broken(read_text(&mut self.from)?),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            })
        };
        read().unwrap_or_else(|_| Next::Broken("it stopped half way".into()))
    }

    /// What is in the file just named. To be read to its end, or [`Body::skip`]ped.
    pub fn body(&mut self) -> Body<'_, R> {
        Body { from: &mut self.from, left: 0, over: false }
    }
}

pub struct Body<'a, R> {
    from: &'a mut R,
    left: usize,
    over: bool,
}

impl<R: Read> Read for Body<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !self.over {
            match read_u32(self.from)? {
                0 => self.over = true,
                DAMAGED => {
                    self.over = true;
                    return Err(io::Error::other("damaged"));
                }
                length => self.left = length as usize,
            }
        }
        if self.over {
            return Ok(0);
        }
        let most = buffer.len().min(self.left);
        let read = self.from.read(&mut buffer[..most])?;
        if read == 0 && most > 0 {
            self.over = true;
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= read;
        Ok(read)
    }
}

impl<R: Read> Body<'_, R> {
    /// Passes over whatever was not wanted, so the next entry can be read.
    pub fn skip(mut self) {
        let _ = io::copy(&mut self, &mut io::sink());
    }
}

fn read_u32(from: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0; 4];
    from.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(from: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    from.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_text(mut from: impl Read) -> io::Result<String> {
    let length = read_u32(&mut from)?;
    // Longer than any path there is.
    if length > 128 << 10 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; length as usize];
    from.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// Starts a reader for `archive`: this same program, asked to be one.
pub fn command(program: &Path, archive: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command
        .arg(ASKED)
        .arg(archive)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console flashing up behind the window.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(not(windows))]
fn send(_archive: &Path, _out: &mut impl Write) -> Result<(), String> {
    Err("only Windows can open that kind of archive here".into())
}

#[cfg(windows)]
fn send(archive: &Path, out: &mut impl Write) -> Result<(), String> {
    use library::{Archive, Kind, Library};

    let library = Library::load()?;
    let gone = |error: io::Error| error.to_string();
    // The rest of them found here, not handed over: a hundred long paths are
    // more than fits on a command line.
    let files = crate::volumes::of(archive).map_or_else(|| vec![archive.into()], |set| set.files);

    // Once over the names alone, so that a bomb is refused before any of it
    // is written.
    let (mut entries, mut promised) = (0u64, 0u64);
    let mut first = Archive::open(&library, &files)?;
    while let Some(entry) = first.next()? {
        if entry.locked {
            return Err("it needs a password".into());
        }
        entries += 1;
        promised = promised.saturating_add(entry.size);
    }
    drop(first);
    out.write_all(MAGIC).map_err(gone)?;
    out.write_all(&entries.to_le_bytes()).map_err(gone)?;
    out.write_all(&promised.to_le_bytes()).map_err(gone)?;

    let mut buffer = vec![0u8; CHUNK];
    let mut second = Archive::open(&library, &files)?;
    while let Some(entry) = second.next()? {
        match entry.kind {
            Kind::Other => {
                out.write_all(&[OTHER]).map_err(gone)?;
                continue;
            }
            Kind::Folder => {
                out.write_all(&[FOLDER]).map_err(gone)?;
                write_text(out, &entry.name).map_err(gone)?;
                continue;
            }
            Kind::File => {}
        }
        out.write_all(&[FILE]).map_err(gone)?;
        write_text(out, &entry.name).map_err(gone)?;
        loop {
            match second.read(&mut buffer) {
                Some(0) => break out.write_all(&0u32.to_le_bytes()).map_err(gone)?,
                Some(read) => {
                    out.write_all(&(read as u32).to_le_bytes()).map_err(gone)?;
                    out.write_all(&buffer[..read]).map_err(gone)?;
                }
                None => break out.write_all(&DAMAGED.to_le_bytes()).map_err(gone)?,
            }
        }
    }
    out.write_all(&[END]).map_err(gone)
}

#[cfg(windows)]
mod library {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;

    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::core::{PCSTR, s, w};

    type Handle = *mut c_void;

    /// The functions this uses, from libarchive's `archive.h` and
    /// `archive_entry.h`.
    pub struct Library {
        new: unsafe extern "C" fn() -> Handle,
        formats: [unsafe extern "C" fn(Handle) -> c_int; 3],
        open: unsafe extern "C" fn(Handle, *const *const u16, usize) -> c_int,
        next: unsafe extern "C" fn(Handle, *mut Handle) -> c_int,
        read: unsafe extern "C" fn(Handle, *mut c_void, usize) -> isize,
        error: unsafe extern "C" fn(Handle) -> *const c_char,
        free: unsafe extern "C" fn(Handle) -> c_int,
        name: unsafe extern "C" fn(Handle) -> *const u16,
        hardlink: unsafe extern "C" fn(Handle) -> *const u16,
        kind: unsafe extern "C" fn(Handle) -> u16,
        size: unsafe extern "C" fn(Handle) -> i64,
        locked: unsafe extern "C" fn(Handle) -> c_int,
    }

    impl Library {
        pub fn load() -> Result<Self, String> {
            const NONE: &str = "this version of Windows cannot open that kind of archive";
            // From System32 and nowhere else, so that no folder this was
            // started in can supply another.
            // SAFETY: a system library, named in full.
            let module =
                unsafe { LoadLibraryExW(w!("archiveint.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                    .map_err(|_| NONE)?;
            let find = |name: PCSTR| {
                // SAFETY: the module was just loaded and is never let go of.
                unsafe { GetProcAddress(module, name) }.ok_or(NONE)
            };
            #[allow(clippy::missing_transmute_annotations, reason = "the fields say it")]
            // SAFETY: each is the function of that name in libarchive 3,
            // whose declarations have not changed in its lifetime.
            unsafe {
                Ok(Self {
                    new: std::mem::transmute(find(s!("archive_read_new"))?),
                    // These three and not all it knows. Some of the others
                    // are lists of files elsewhere on the disk.
                    formats: [
                        std::mem::transmute(find(s!("archive_read_support_format_rar"))?),
                        std::mem::transmute(find(s!("archive_read_support_format_rar5"))?),
                        std::mem::transmute(find(s!("archive_read_support_format_7zip"))?),
                    ],
                    open: std::mem::transmute(find(s!("archive_read_open_filenames_w"))?),
                    next: std::mem::transmute(find(s!("archive_read_next_header"))?),
                    read: std::mem::transmute(find(s!("archive_read_data"))?),
                    error: std::mem::transmute(find(s!("archive_error_string"))?),
                    free: std::mem::transmute(find(s!("archive_read_free"))?),
                    name: std::mem::transmute(find(s!("archive_entry_pathname_w"))?),
                    hardlink: std::mem::transmute(find(s!("archive_entry_hardlink_w"))?),
                    kind: std::mem::transmute(find(s!("archive_entry_filetype"))?),
                    size: std::mem::transmute(find(s!("archive_entry_size"))?),
                    locked: std::mem::transmute(find(s!("archive_entry_is_encrypted"))?),
                })
            }
        }
    }

    pub enum Kind {
        File,
        Folder,
        Other,
    }

    pub struct Entry {
        pub name: String,
        pub kind: Kind,
        pub size: u64,
        pub locked: bool,
    }

    pub struct Archive<'a> {
        library: &'a Library,
        handle: Handle,
    }

    impl Drop for Archive<'_> {
        fn drop(&mut self) {
            // SAFETY: made by `new`, and freed once.
            unsafe { (self.library.free)(self.handle) };
        }
    }

    impl<'a> Archive<'a> {
        pub fn open(library: &'a Library, files: &[PathBuf]) -> Result<Self, String> {
            // Given none it would read what is typed at it, for ever.
            if files.is_empty() {
                return Err("there is nothing to open".into());
            }
            let wide: Vec<Vec<u16>> = files
                .iter()
                .map(|path| path.as_os_str().encode_wide().chain([0]).collect())
                .collect();
            let names: Vec<*const u16> =
                wide.iter().map(|path| path.as_ptr()).chain([std::ptr::null()]).collect();
            // SAFETY: the handle is the library's own, every path ends in a
            // zero and the list of them in a null, and all outlive the call.
            unsafe {
                let handle = (library.new)();
                if handle.is_null() {
                    return Err("there was not enough memory to open it".into());
                }
                let archive = Self { library, handle };
                for format in library.formats {
                    format(handle);
                }
                if (library.open)(handle, names.as_ptr(), 1 << 20) < 0 {
                    return Err(archive.why());
                }
                Ok(archive)
            }
        }

        pub fn next(&mut self) -> Result<Option<Entry>, String> {
            // Warnings are -20 and mean it carried on; below that it did not.
            const WARNED: c_int = -20;
            let mut entry: Handle = std::ptr::null_mut();
            // SAFETY: the entry belongs to the archive and is read before
            // the archive is moved on.
            unsafe {
                match (self.library.next)(self.handle, &mut entry) {
                    1 => return Ok(None),
                    code if code < WARNED => return Err(self.why()),
                    _ => {}
                }
                let linked = !(self.library.hardlink)(entry).is_null();
                let kind = match (self.library.kind)(entry) & 0xF000 {
                    0x8000 if !linked => Kind::File,
                    0x4000 => Kind::Folder,
                    _ => Kind::Other,
                };
                Ok(Some(Entry {
                    name: text((self.library.name)(entry)),
                    kind,
                    size: (self.library.size)(entry).max(0) as u64,
                    locked: (self.library.locked)(entry) > 0,
                }))
            }
        }

        /// `None` for bytes that could not be read, or were not what the
        /// archive says they should be.
        pub fn read(&mut self, buffer: &mut [u8]) -> Option<usize> {
            // SAFETY: at most the buffer's own length is asked for.
            let read = unsafe {
                (self.library.read)(self.handle, buffer.as_mut_ptr().cast(), buffer.len())
            };
            usize::try_from(read).ok()
        }

        fn why(&self) -> String {
            // SAFETY: null, or a string that lasts until the next call.
            let said = unsafe {
                let said = (self.library.error)(self.handle);
                if said.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(said).to_string_lossy().into_owned()
                }
            };
            let lower = said.to_lowercase();
            if lower.contains("encrypt") || lower.contains("passphrase") {
                "it needs a password".into()
            } else if said.is_empty() || lower.contains("unrecognized archive") {
                "it could not be read as an archive".into()
            } else {
                format!("it could not be read ({said})")
            }
        }
    }

    /// Empty for a name that is not there or is not text, which is refused
    /// later like any other name that says nothing.
    unsafe fn text(wide: *const u16) -> String {
        if wide.is_null() {
            return String::new();
        }
        let mut length = 0;
        // SAFETY: it ends in a zero, as the library promises.
        let units = unsafe {
            while *wide.add(length) != 0 {
                length += 1;
            }
            std::slice::from_raw_parts(wide, length)
        };
        String::from_utf16(units).unwrap_or_default()
    }
}
