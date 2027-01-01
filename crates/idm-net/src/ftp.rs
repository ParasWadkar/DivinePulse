//! FTP and FTPS downloads.
//!
//! Run on a blocking thread rather than through an async client. FTP is a
//! sequence of round trips on a control connection — log in, set the type,
//! ask the size, seek, then open a second connection for the bytes — and
//! that reads far more clearly as straight-line code than as a state
//! machine. One download occupies one thread for its duration, which is the
//! same bargain the writer and the journal already make.
//!
//! Resume is `REST`: an offset sent before `RETR`, after which the server
//! starts there. Servers that refuse it are common enough that a refusal is
//! handled rather than treated as failure — the download starts again from
//! the beginning, having lost nothing but time.
//!
//! What this does not do is split one file across several connections.
//! Opening four control connections to an FTP server to quarter a file is a
//! good way to be disconnected: unlike an HTTP origin, an FTP server
//! usually counts logins per user and means it.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use suppaftp::native_tls::TlsConnector;
use suppaftp::types::FileType;
use suppaftp::{FtpStream, NativeTlsConnector, NativeTlsFtpStream};
use url::Url;

use idm_core::win::prealloc;

use crate::cause::Cause;
use crate::place::working_file;

#[derive(Debug, thiserror::Error)]
pub enum FtpError {
    #[error("ftp: {0}")]
    Protocol(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Refused(String),
    /// The server's own no, by its number. Everything from 500 up is one it
    /// means; what is below is about this moment.
    #[error("{said}")]
    Denied { code: u32, said: String },
}

impl FtpError {
    /// As [`crate::download::DownloadError::kind`], for the same readers.
    pub fn kind(&self) -> crate::download::ErrorKind {
        use crate::download::ErrorKind;
        match self {
            // The library says both in words, and only the words differ.
            Self::Protocol(said) if said.to_ascii_lowercase().contains("connect") => {
                ErrorKind::Network
            }
            Self::Protocol(_) | Self::Denied { .. } => ErrorKind::Server,
            Self::Io(error) => ErrorKind::of_io(error),
            Self::Refused(_) => ErrorKind::Unsupported,
        }
    }

    /// What to make of it.
    pub fn cause(&self) -> Cause<'_> {
        match self {
            Self::Protocol(_) => Cause::Passing,
            Self::Io(error) => Cause::of_io(error),
            Self::Refused(_) => Cause::Final,
            Self::Denied { code: 530, .. } => Cause::LoginRefused,
            Self::Denied { code: 550, .. } => Cause::Missing,
            Self::Denied { .. } => Cause::Final,
        }
    }
}

type Result<T> = std::result::Result<T, FtpError>;

#[derive(Debug, Clone)]
pub struct FtpOptions {
    pub output_dir: PathBuf,
    pub filename: Option<String>,
    /// Credentials, when the URL does not carry them.
    ///
    /// Preferred over putting them in the address: a URL is logged, shown in
    /// a job list and kept in history, and a password in one ends up in all
    /// three.
    pub username: Option<String>,
    pub password: Option<String>,
    /// Pick up where a previous attempt stopped, if the server allows it.
    pub resume: bool,
    /// The engine-wide speed limit, if there is one.
    pub limiter: Option<std::sync::Arc<crate::limiter::RateLimiter>>,
    /// Where the file is, which may be renamed under it.
    pub place: std::sync::Arc<crate::place::Place>,
}

impl FtpOptions {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            filename: None,
            username: None,
            password: None,
            resume: true,
            limiter: None,
            place: std::sync::Arc::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FtpReport {
    pub path: PathBuf,
    pub bytes: u64,
    /// How much was already on disk and not fetched again.
    pub resumed_bytes: u64,
    pub secure: bool,
}

/// What an FTP address resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    /// Absolute path on the server.
    pub path: String,
    pub filename: String,
    pub username: String,
    pub password: String,
    /// `ftps://`, meaning TLS is required rather than merely offered.
    pub secure: bool,
}

/// Whether this is an address this module handles.
pub fn handles(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("ftp://") || lower.starts_with("ftps://")
}

/// Picks apart an FTP address.
///
/// Anonymous by default, which is what a bare `ftp://host/file` means and
/// what every public archive expects.
pub fn parse(url: &str, options: &FtpOptions) -> Result<Target> {
    let parsed = Url::parse(url.trim())
        .map_err(|_| FtpError::Refused(format!("{url} is not a usable address")))?;

    let secure = match parsed.scheme() {
        "ftp" => false,
        "ftps" => true,
        other => return Err(FtpError::Refused(format!("{other} is not an FTP address"))),
    };

    let host = parsed
        .host_str()
        .ok_or_else(|| FtpError::Refused("that address names no host".to_owned()))?
        .to_owned();
    let port = parsed.port().unwrap_or(21);

    let path = parsed.path().to_owned();
    if path.is_empty() || path.ends_with('/') {
        return Err(FtpError::Refused("that address names a directory, not a file".to_owned()));
    }

    // Percent-decoded, because a filename with a space arrives as %20 and the
    // server expects the real character.
    let decoded = percent_decode(&path);
    let leaf = decoded.rsplit('/').next().unwrap_or("download.bin");
    let filename = options
        .filename
        .clone()
        .or_else(|| sanitise(leaf))
        .unwrap_or_else(|| "download.bin".to_owned());

    // Credentials from the options win over the address: putting them in a
    // URL means they reach the job list, the history and any log line that
    // prints it.
    let username = options
        .username
        .clone()
        .or_else(|| (!parsed.username().is_empty()).then(|| percent_decode(parsed.username())))
        .unwrap_or_else(|| "anonymous".to_owned());
    let password = options
        .password
        .clone()
        .or_else(|| parsed.password().map(percent_decode))
        // What every anonymous FTP server has expected for forty years.
        .unwrap_or_else(|| "anonymous@".to_owned());

    Ok(Target { host, port, path: decoded, filename, username, password, secure })
}

/// Fetches a file over FTP or FTPS.
pub async fn download<F>(url: &str, options: &FtpOptions, mut progress: F) -> Result<FtpReport>
where
    F: FnMut(u64, Option<u64>) + Send + 'static,
{
    let target = parse(url, options)?;
    let options = options.clone();
    // The transfer runs on a blocking thread, which can still wait on the
    // async limiter through a handle to the runtime it came from.
    let runtime = tokio::runtime::Handle::current();

    // Dropping this future does not stop the thread: nothing can. Pausing a
    // download, or the watchdog giving up on it, would otherwise leave the
    // old transfer appending to the same part file as the one that replaced
    // it. So the thread holds one half of this and looks for the other.
    let wanted = std::sync::Arc::new(());
    let still = std::sync::Arc::downgrade(&wanted);

    let outcome = tokio::task::spawn_blocking(move || {
        fetch(&target, &options, &mut progress, &runtime, &still)
    })
    .await
    .map_err(|error| FtpError::Protocol(error.to_string()))?;
    drop(wanted);
    outcome
}

/// How long the server may say nothing before the transfer is given up.
///
/// Without one a server that goes silent holds its thread, and its login,
/// for as long as the program runs.
const SILENCE: std::time::Duration = std::time::Duration::from_secs(60);

fn fetch<F>(
    target: &Target,
    options: &FtpOptions,
    progress: &mut F,
    runtime: &tokio::runtime::Handle,
    still: &std::sync::Weak<()>,
) -> Result<FtpReport>
where
    F: FnMut(u64, Option<u64>),
{
    std::fs::create_dir_all(&options.output_dir)?;
    let final_path = options.place.begin(options.output_dir.join(&target.filename));

    let address = format!("{}:{}", target.host, target.port);

    if target.secure {
        let stream = NativeTlsFtpStream::connect(&address).map_err(protocol)?;
        let connector =
            TlsConnector::new().map_err(|error| FtpError::Protocol(error.to_string()))?;
        let mut stream = stream
            .into_secure(NativeTlsConnector::from(connector), &target.host)
            .map_err(protocol)?;
        transfer(&mut stream, target, options, &final_path, progress, runtime, still)
    } else {
        let mut stream = FtpStream::connect(&address).map_err(protocol)?;
        transfer(&mut stream, target, options, &final_path, progress, runtime, still)
    }
}

/// The part that is the same whether or not TLS is in the way.
#[allow(clippy::too_many_arguments)]
fn transfer<T, F>(
    stream: &mut suppaftp::ImplFtpStream<T>,
    target: &Target,
    options: &FtpOptions,
    final_path: &Path,
    progress: &mut F,
    runtime: &tokio::runtime::Handle,
    still: &std::sync::Weak<()>,
) -> Result<FtpReport>
where
    T: suppaftp::TlsStream,
    F: FnMut(u64, Option<u64>),
{
    let part_path = &working_file(final_path, "idmpart");
    stream.get_ref().set_read_timeout(Some(SILENCE))?;
    stream.login(&target.username, &target.password).map_err(protocol)?;
    // Binary, always. The default is ASCII, which rewrites line endings in
    // transit and quietly corrupts every file that is not text.
    stream.transfer_type(FileType::Binary).map_err(protocol)?;

    // SIZE is optional and some servers refuse it; an unknown total is
    // workable, it only means no percentage.
    let total = stream.size(&target.path).ok().map(|size| size as u64);

    let already =
        if options.resume { std::fs::metadata(part_path).map(|m| m.len()).unwrap_or(0) } else { 0 };

    // Never resume past the end: a part file larger than the remote file
    // means the two are not the same file.
    let resume_from = match (already, total) {
        (0, _) => 0,
        (have, Some(size)) if have >= size => 0,
        (have, _) => have,
    };

    let mut resumed = resume_from;
    if resume_from > 0 {
        // This only records the offset. `REST` is sent as part of the
        // retrieve below, so a server that refuses it fails there and not
        // here — which is why the fallback is around the retrieve.
        let _ = stream.resume_transfer(resume_from as usize);
    }

    let mut reader = match stream.retr_as_stream(&target.path) {
        Ok(reader) => reader,
        Err(error) if resumed > 0 => {
            // Plenty of servers refuse `REST`. Starting from the beginning
            // costs time and nothing else, which is a far better answer
            // than refusing to download at all.
            tracing::info!(
                host = %target.host,
                %error,
                "the server would not resume; fetching the whole file"
            );
            let _ = stream.resume_transfer(0);
            resumed = 0;
            stream.retr_as_stream(&target.path).map_err(protocol)?
        }
        Err(error) => return Err(protocol(error)),
    };
    reader.get_ref().get_ref().set_read_timeout(Some(SILENCE))?;
    let stopped = || FtpError::Refused("the download was stopped".to_owned());
    if still.strong_count() == 0 {
        return Err(stopped());
    }

    // Opened after the retrieve, because whether this appends or truncates
    // depends on whether the server agreed to resume.
    let mut sink = if resumed > 0 {
        std::fs::OpenOptions::new().append(true).open(part_path)?
    } else {
        std::fs::File::create(part_path)?
    };
    options.place.opened();
    let mut written = resumed;
    let mut buffer = vec![0u8; 256 * 1024];

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        // Checked between the read, which is where the waiting happens, and
        // the write, which is what must not happen twice.
        if still.strong_count() == 0 {
            return Err(stopped());
        }
        sink.write_all(&buffer[..read])?;
        written += read as u64;
        progress(written, total);

        if let Some(limiter) = &options.limiter
            && limiter.rate() > 0
        {
            runtime.block_on(limiter.take(read));
        }
    }
    sink.flush()?;
    drop(sink);

    // The data connection has to be closed and acknowledged on the control
    // connection, or the next command reads the transfer's completion reply
    // and everything after is one response out of step.
    reader.finish().map_err(protocol)?;
    let _ = stream.quit();

    if let Some(size) = total
        && written != size
    {
        return Err(FtpError::Protocol(format!("the server said {size} bytes and sent {written}")));
    }

    let scheme = if target.secure { "ftps" } else { "ftp" };
    // Marked as having come from outside, like any other download. Without the
    // name and password: the mark can be read by anybody who gets the file.
    let from = format!("{scheme}://{}{}", target.host, target.path);
    let path = options.place.finish(final_path, |path, whole| {
        prealloc::finalize(&working_file(path, "idmpart"), whole, &from, "")
    })?;
    Ok(FtpReport {
        path,
        bytes: written,
        resumed_bytes: resumed,
        // Read from where it was decided rather than passed alongside it.
        secure: target.secure,
    })
}

/// Turns an FTP error into a message, without the credentials.
///
/// suppaftp's errors quote the command that failed, and the command that
/// failed is sometimes `PASS`.
fn protocol(error: suppaftp::FtpError) -> FtpError {
    if let suppaftp::FtpError::UnexpectedResponse(response) = &error {
        return refusal(response.status.code(), &String::from_utf8_lossy(&response.body), &error);
    }
    let text = error.to_string();
    let cleaned =
        if text.contains("PASS") { "the server rejected the credentials".to_owned() } else { text };
    FtpError::Protocol(cleaned)
}

/// What a server's no comes to.
fn refusal(code: u32, body: &str, error: &dyn std::fmt::Display) -> FtpError {
    let words = body.to_ascii_lowercase();
    // The number for a wrong password is also what a full server says to
    // somebody it would let in a minute from now.
    let full = ["too many", "maximum", "try again", "limit", "busy", "connections"]
        .iter()
        .any(|word| words.contains(word));
    match code {
        530 if !full => {
            FtpError::Denied { code, said: "the server rejected the credentials".to_owned() }
        }
        550 => FtpError::Denied { code, said: "the server has no such file for us".to_owned() },
        500.. if !full => FtpError::Denied { code, said: format!("ftp: {error}") },
        _ => FtpError::Protocol(error.to_string()),
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A leaf name that cannot escape the output directory.
fn sanitise(name: &str) -> Option<String> {
    let trimmed = name.trim().trim_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_no_is_told_from_a_not_now() {
        let cause = |code, body: &str| match refusal(code, body, &body).cause() {
            Cause::Passing => "passing",
            Cause::LoginRefused => "login",
            Cause::Missing => "missing",
            Cause::Final => "final",
            other => panic!("{other:?}"),
        };
        assert_eq!(cause(530, "530 Login incorrect."), "login");
        assert_eq!(cause(530, "530 Sorry, the maximum number of clients (50)"), "passing");
        assert_eq!(cause(421, "421 Too many users"), "passing");
        assert_eq!(cause(426, "426 Connection closed"), "passing");
        assert_eq!(cause(550, "550 No such file"), "missing");
        assert_eq!(cause(502, "502 Command not implemented"), "final");
    }

    fn options() -> FtpOptions {
        FtpOptions::new("D:/downloads")
    }

    #[test]
    fn ftp_and_ftps_addresses_are_recognised() {
        assert!(handles("ftp://example.invalid/a.bin"));
        assert!(handles("FTPS://example.invalid/a.bin"));
        assert!(!handles("https://example.invalid/a.bin"));
        assert!(!handles("sftp://example.invalid/a.bin"), "sftp is a different protocol");
    }

    #[test]
    fn a_bare_address_logs_in_anonymously() {
        // What every public archive expects, and what a bare ftp:// means.
        let target = parse("ftp://ftp.example.invalid/pub/file.iso", &options()).unwrap();
        assert_eq!(target.username, "anonymous");
        assert_eq!(target.password, "anonymous@");
        assert_eq!(target.port, 21, "the default port");
        assert_eq!(target.path, "/pub/file.iso");
        assert_eq!(target.filename, "file.iso");
        assert!(!target.secure);
    }

    #[test]
    fn ftps_is_a_different_scheme_not_a_preference() {
        let target = parse("ftps://example.invalid/a.bin", &options()).unwrap();
        assert!(target.secure, "ftps:// means TLS is required");
    }

    #[test]
    fn credentials_in_the_address_are_read_but_options_win() {
        // A URL reaches the job list, the history and any log line that
        // prints it, so credentials passed separately must take precedence.
        let url = "ftp://someone:hunter2@example.invalid/a.bin";
        let target = parse(url, &options()).unwrap();
        assert_eq!(target.username, "someone");
        assert_eq!(target.password, "hunter2");

        let mut with_options = options();
        with_options.username = Some("other".into());
        with_options.password = Some("secret".into());
        let target = parse(url, &with_options).unwrap();
        assert_eq!(target.username, "other");
        assert_eq!(target.password, "secret");
    }

    #[test]
    fn percent_escapes_are_undone_for_the_server() {
        // The server expects the real character; %20 would name a different
        // file, or none.
        let target = parse("ftp://example.invalid/my%20folder/a%20file.bin", &options()).unwrap();
        assert_eq!(target.path, "/my folder/a file.bin");
        assert_eq!(target.filename, "a file.bin");
    }

    #[test]
    fn a_nonstandard_port_is_honoured() {
        let target = parse("ftp://example.invalid:2121/a.bin", &options()).unwrap();
        assert_eq!(target.port, 2121);
    }

    #[test]
    fn a_directory_address_is_refused_rather_than_guessed_at() {
        assert!(parse("ftp://example.invalid/pub/", &options()).is_err());
        assert!(parse("ftp://example.invalid/", &options()).is_err());
    }

    #[test]
    fn a_name_from_the_server_cannot_escape_the_output_directory() {
        // The path comes from whoever published the address.
        for hostile in [
            "ftp://x.invalid/a/..%2f..%2fwindows%2fsystem32%2fdrivers",
            "ftp://x.invalid/%2e%2e%2f%2e%2e%2fsecrets",
            "ftp://x.invalid/a/b/c:stream",
        ] {
            let target = parse(hostile, &options()).unwrap();
            assert!(!target.filename.contains(['/', '\\', ':']), "{}", target.filename);
            assert!(!target.filename.contains(".."), "{}", target.filename);
        }
    }

    #[test]
    fn a_suggested_name_overrides_the_one_on_the_server() {
        let mut chosen = options();
        chosen.filename = Some("renamed.iso".into());
        let target = parse("ftp://x.invalid/pub/original.iso", &chosen).unwrap();
        assert_eq!(target.filename, "renamed.iso");
        assert_eq!(target.path, "/pub/original.iso", "the remote path is unchanged");
    }

    #[test]
    fn a_failed_login_does_not_repeat_the_password_back() {
        // suppaftp quotes the command that failed, and that command is
        // sometimes PASS.
        let error =
            protocol(suppaftp::FtpError::UnexpectedResponse(suppaftp::types::Response::new(
                suppaftp::Status::NotLoggedIn,
                b"PASS hunter2 rejected".to_vec(),
            )));
        let text = error.to_string();
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn nonsense_addresses_are_errors_not_panics() {
        for url in ["", "ftp://", "ftp:///a", "not a url", "ftp://[::1"] {
            let _ = parse(url, &options());
        }
    }
}
