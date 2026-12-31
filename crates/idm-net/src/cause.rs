//! Why a transfer that is not an ordinary HTTP download stopped.
//!
//! FTP, SFTP and streams each have errors of their own, and for a long time
//! whoever asked got only the words. So everything was taken for a network
//! that would come back: a wrong password was sent again every fifteen
//! seconds for as long as the app ran, and a film that is protected was
//! "reconnecting" for ever.

use std::io;

/// What stopped it, as far as deciding what to do next goes.
#[derive(Debug)]
pub enum Cause<'a> {
    /// The connection, or a server having a bad minute. Worth another try.
    Passing,
    /// It will be the same the next time.
    Final,
    /// The name or the password was turned down.
    LoginRefused,
    /// There is nothing at that address, or nothing for us.
    Missing,
    /// What an HTTP server answered instead.
    Status(u16),
    /// This machine could not write it down.
    Disk(&'a io::Error),
}

impl<'a> Cause<'a> {
    /// Whose an I/O error was. A disk says what is wrong with it; anything
    /// that does not is taken for the network, which has many more ways.
    pub(crate) fn of_io(error: &'a io::Error) -> Self {
        use io::ErrorKind;
        match error.kind() {
            ErrorKind::StorageFull
            | ErrorKind::QuotaExceeded
            | ErrorKind::FileTooLarge
            | ErrorKind::PermissionDenied
            | ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidFilename
            | ErrorKind::ReadOnlyFilesystem => Self::Disk(error),
            _ => Self::Passing,
        }
    }
}
