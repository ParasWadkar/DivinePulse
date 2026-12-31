//! Why a download stopped, said twice: once for the person and once for whoever
//! has to debug it.
//!
//! Every error in this program already knows exactly what went wrong — the
//! preallocation failure carries the volume and the byte counts, the probe
//! carries the HTTP status, the fetch carries how far it got. All of it used to
//! be destroyed in one line, `error.to_string()`, before anything was written
//! down. What reached the history row was a sentence, and a sentence can only
//! be re-read, never re-examined: to find out whether a download died of a 403
//! or a 404 you had to match English prose.
//!
//! So classification happens here, while the typed error is still typed, and
//! produces three things that are kept apart on purpose:
//!
//! * a [`Kind`], which is a code the interface can switch on,
//! * a `summary`, one short line that answers "what went wrong?" and stops,
//! * a `detail`, the full technical text, kept for the one person in a hundred
//!   who opens it.
//!
//! The summary is allowed to do arithmetic the reader should not have to. A
//! download needing 190.95 GB on a disk with 180.74 GB free is reported as
//! "10.21 GB more space required", because the subtraction is the answer and
//! the two operands are merely how it was arrived at.

use idm_core::sched::probe::{ProbeOutcome, RestartReason, is_worth_waiting_for};
use idm_core::win::prealloc::PreallocError;
use idm_net::cause::Cause;
use idm_net::download::DownloadError;
use idm_net::fetch::FetchError;

/// What went wrong, as a thing the interface can reason about.
///
/// The groupings are the ones a person would use when deciding what to do
/// next: a storage problem is theirs to fix, a server problem is worth
/// retrying later, a URL problem needs a new address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    StorageInsufficientSpace,
    StoragePermissionDenied,
    StorageDestinationUnavailable,

    ServerRangesUnsupported,
    ServerUnavailable,
    ServerConnectionRefused,

    HttpBadRequest,
    HttpForbidden,
    HttpNotFound,
    HttpServerError,

    UrlExpired,
    UrlInvalid,
    UrlRedirectFailure,

    /// The site wants a password, and none that we have satisfies it.
    ///
    /// Its own kind rather than `HttpForbidden`, because what the person
    /// should do about it is completely different: a forbidden download
    /// usually wants a fresh address, and this one wants a password. The
    /// window offers Sign in on this and New link on the other.
    AuthRequired,

    /// The proxy in between wants a password, which is not the same thing
    /// as the site wanting one: the password goes against the proxy
    /// address, and the site may be perfectly happy to serve anonymously.
    ProxyAuthRequired,

    DownloadInterrupted,
    DownloadIntegrity,
    DownloadUnknownSize,

    /// Windows Defender found something in the finished file.
    ///
    /// Not a download problem: the transfer worked perfectly and the file
    /// is exactly what the server sent. What is wrong is the file, which
    /// is why this is its own kind and why the interface offers Delete
    /// file on it and on nothing else.
    ContentInfected,

    /// Nothing matched. The raw text is still in the detail, which is the
    /// whole reason this variant is allowed to exist rather than forcing a
    /// wrong guess into one of the others.
    Unclassified,
}

impl Kind {
    /// The stable string written to the database and read by the interface.
    ///
    /// Dotted rather than nested, so one column holds it and a prefix match
    /// still finds a whole category.
    pub fn code(self) -> &'static str {
        match self {
            Self::StorageInsufficientSpace => "storage.insufficient_space",
            Self::StoragePermissionDenied => "storage.permission_denied",
            Self::StorageDestinationUnavailable => "storage.destination_unavailable",
            Self::ServerRangesUnsupported => "server.ranges_unsupported",
            Self::ServerUnavailable => "server.unavailable",
            Self::ServerConnectionRefused => "server.connection_refused",
            Self::HttpBadRequest => "http.bad_request",
            Self::HttpForbidden => "http.forbidden",
            Self::HttpNotFound => "http.not_found",
            Self::HttpServerError => "http.server_error",
            Self::AuthRequired => "auth.required",
            Self::ProxyAuthRequired => "auth.proxy_required",
            Self::UrlExpired => "url.expired",
            Self::UrlInvalid => "url.invalid",
            Self::UrlRedirectFailure => "url.redirect_failure",
            Self::DownloadInterrupted => "download.interrupted",
            Self::DownloadIntegrity => "download.integrity",
            Self::DownloadUnknownSize => "download.unknown_size",
            Self::ContentInfected => "content.infected",
            Self::Unclassified => "unknown.unclassified",
        }
    }

    /// Whether a new address is what would fix this.
    ///
    /// The interface offers "Replace URL" on exactly these, rather than on
    /// everything that failed, because offering it on a full disk is an
    /// invitation to waste time.
    pub fn wants_new_url(self) -> bool {
        // "Bad request" too: it is what Google's file servers say to a link
        // that has run out.
        matches!(
            self,
            Self::UrlExpired | Self::HttpNotFound | Self::HttpForbidden | Self::HttpBadRequest
        )
    }
}

/// A stopped download, explained.
#[derive(Debug, Clone)]
pub struct Failure {
    pub kind: Kind,
    /// One short line. No status codes, no byte arithmetic left undone.
    pub summary: String,
    /// Everything the error actually said, for Technical details.
    pub detail: String,
    /// True when the network went away rather than the download being
    /// impossible. See [`DownloadError::is_transient`].
    pub transient: bool,
    /// Set when the server answered and said not now, with how long it asked
    /// to be left alone for. Nothing, if it did not say.
    ///
    /// Not the same as a network that is away. That comes back by itself and
    /// nobody is bothered by the asking; a server that is struggling is, and
    /// one that is broken for good says the same thing.
    pub busy: Option<std::time::Duration>,
}

impl Failure {
    /// For the transports whose errors are not [`DownloadError`].
    ///
    /// They run over a network that can go away, so another try is the same
    /// bet as for HTTP. Not for what is known to be final: this is tried again
    /// for ever. See [`Failure::from_cause`].
    pub fn from_transport(error: impl std::fmt::Display) -> Self {
        let detail = error.to_string();
        Self {
            kind: Kind::Unclassified,
            summary: first_sentence(&detail),
            detail,
            transient: true,
            busy: None,
        }
    }

    /// For a torrent, which was running and stopped by itself.
    ///
    /// Its peers coming and going does not do that, so it is nearly always the
    /// disk. The library says so in words, with Windows' number at the end.
    pub fn from_torrent(reason: &str) -> Self {
        let number = reason
            .rsplit_once("(os error ")
            .and_then(|(_, rest)| rest.split(')').next())
            .and_then(|digits| digits.parse().ok());
        let Some(number) = number else { return Self::from_transport(reason) };
        let mut failure = Self::from(DownloadError::Io(std::io::Error::from_raw_os_error(number)));
        failure.detail = reason.to_owned();
        failure
    }

    /// For FTP, SFTP and streams, which know why they stopped.
    pub fn from_cause(error: &impl std::fmt::Display, cause: Cause<'_>) -> Self {
        let (kind, summary) = match cause {
            Cause::Passing => return Self::from_transport(error),
            Cause::Final => return Self::from_tool(error),
            Cause::Status(status) => {
                let asked = is_worth_waiting_for(status);
                let mut failure = if asked {
                    Self::from(DownloadError::Busy { status, retry_after: None })
                } else {
                    let (kind, summary) = from_status(status);
                    Self { kind, summary, ..Self::from_tool("") }
                };
                failure.detail = error.to_string();
                return failure;
            }
            // Both are put right in the address, which is where the name and
            // the password for these are kept.
            Cause::LoginRefused => {
                (Kind::HttpForbidden, "The server did not accept the name or password".into())
            }
            Cause::Missing => (Kind::HttpNotFound, "The file is no longer at that address".into()),
            Cause::Disk(io) => from_io(io),
        };
        Self { kind, summary, ..Self::from_tool(error) }
    }

    /// A helper program that ran and refused.
    ///
    /// Not transient, unlike [`Failure::from_transport`], and the
    /// difference is the point. A network transport failing is a bet worth
    /// taking again: the link may come back. A tool that has just examined
    /// the address and said it cannot handle it will say so again, every
    /// few seconds, for as long as the retry loop keeps asking -- and each
    /// ask is a fresh process. Measured: an "Unsupported URL" from yt-dlp
    /// cycled running, reconnecting, running, indefinitely.
    ///
    /// Erring towards permanent on purpose. A genuine blip inside the tool
    /// is possible and is the rarer case, and "Try again" is one click
    /// away; the opposite mistake spins forever on its own.
    pub fn from_tool(error: impl std::fmt::Display) -> Self {
        let detail = error.to_string();
        Self {
            kind: Kind::Unclassified,
            summary: first_sentence(&detail),
            detail,
            transient: false,
            busy: None,
        }
    }

    /// A page that might have a video on it, and nothing here to look.
    ///
    /// The refusal stays what it was. What is added is the way out, because
    /// "a web page, not a file" reads as the end of the matter.
    pub fn for_want_of_yt_dlp(mut self) -> Self {
        if self.summary == A_PAGE {
            self.summary =
                "A web page. To get its video, add yt-dlp in Settings, Video tools".into();
        }
        self
    }

    /// A download that stopped because nobody answered it.
    ///
    /// Permanent, and for the same reason [`Failure::from_tool`] is: trying
    /// again straight away would ask the same question into the same empty
    /// room, every few seconds, for as long as the retry loop kept asking.
    /// The way out is somebody starting it again, which asks afresh.
    pub fn unanswered(detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self {
            kind: Kind::Unclassified,
            summary: first_sentence(&detail),
            detail,
            transient: false,
            busy: None,
        }
    }

    /// A download that stopped sending without anyone saying why.
    ///
    /// The stall watchdog notices an absence rather than catching an error,
    /// so there is no typed error to classify: all it knows is that no byte
    /// has reached the disk for a while. That is still a kind.
    pub fn stalled() -> Self {
        Self {
            kind: Kind::DownloadInterrupted,
            summary: "The connection went away".into(),
            detail: "no bytes reached the disk before the stall timeout".into(),
            transient: true,
            busy: None,
        }
    }
}

/// The summary for an address that turned out to be a page.
const A_PAGE: &str = "That address is a web page, not a file";

impl From<DownloadError> for Failure {
    fn from(error: DownloadError) -> Self {
        let transient = error.is_transient();
        let busy = match &error {
            DownloadError::Busy { retry_after, .. } => Some(retry_after.unwrap_or_default()),
            _ => None,
        };
        let detail = error.to_string();
        let (kind, summary) = classify(&error);
        Self { kind, summary, detail, transient, busy }
    }
}

/// The whole taxonomy, as one match over the errors this program can raise.
///
/// Anything genuinely unmatched lands on [`Kind::Unclassified`] with the
/// error's own first sentence, which is worse than a written summary and
/// better than a guess.
fn classify(error: &DownloadError) -> (Kind, String) {
    match error {
        // The one error that already knows the number the reader wants. The
        // shortfall is what they have to act on; `needed` and `available` are
        // only how it was worked out, and are left for Technical details.
        DownloadError::Prealloc(PreallocError::InsufficientSpace { needed, available, .. }) => (
            Kind::StorageInsufficientSpace,
            format!("{} more space required", human(needed.saturating_sub(*available))),
        ),
        DownloadError::Prealloc(PreallocError::Io(io)) => from_io(io),
        DownloadError::Prealloc(PreallocError::TooBigForFat32 { .. }) => (
            Kind::StorageDestinationUnavailable,
            "That drive is FAT32, which cannot hold a file over 4 GB".into(),
        ),

        DownloadError::Io(io) => from_io(io),
        DownloadError::Fetch(FetchError::Write(io)) => from_io(io),

        DownloadError::NoRangeSupport => {
            (Kind::ServerRangesUnsupported, "Server doesn't support parallel downloads".into())
        }
        DownloadError::UnknownLength
        | DownloadError::Unusable(ProbeOutcome::SingleStreamUnknownLength) => {
            (Kind::DownloadUnknownSize, "Unable to determine file size".into())
        }

        // The same code as no length, because it means the same thing to
        // whatever acts on it: this is a page, and what is wanted may be the
        // video it is about.
        DownloadError::WebPage => (Kind::DownloadUnknownSize, A_PAGE.into()),

        // A changed file by another road: what is there is not what was
        // wanted, and asking again will not make it so.
        DownloadError::AnotherFile => {
            (Kind::DownloadIntegrity, "The server sends something else when asked again".into())
        }

        DownloadError::Unusable(outcome) => from_probe(outcome),
        DownloadError::Busy { status: 429, .. } => {
            (Kind::ServerUnavailable, "The server asked us to slow down".into())
        }
        DownloadError::Busy { status: 503, .. } => {
            (Kind::ServerUnavailable, "The server is busy".into())
        }
        DownloadError::Busy { status, .. } => {
            (Kind::HttpServerError, format!("Server error (HTTP {status})"))
        }

        DownloadError::RepresentationChanged => {
            (Kind::DownloadIntegrity, "The file changed on the server mid-download".into())
        }
        DownloadError::Journal(_) => {
            (Kind::DownloadIntegrity, "The resume record did not match the file".into())
        }

        DownloadError::CutShort { .. } => (
            Kind::DownloadInterrupted,
            "The connection kept breaking, and this server cannot resume".into(),
        ),
        DownloadError::Stalled { attempts } => {
            (Kind::DownloadInterrupted, format!("Gave up after {attempts} attempts"))
        }

        // `is_connect` is the one distinction worth drawing here: nothing
        // answered at all, versus a conversation that started and broke.
        DownloadError::Request(source) | DownloadError::Fetch(FetchError::Request(source)) => {
            if source.is_connect() {
                (Kind::ServerConnectionRefused, "Could not reach the server".into())
            } else if source.is_timeout() {
                (Kind::ServerUnavailable, "The server stopped responding".into())
            } else {
                (Kind::DownloadInterrupted, "Connection interrupted".into())
            }
        }
        DownloadError::Fetch(FetchError::Body { .. }) => {
            (Kind::DownloadInterrupted, "Connection interrupted".into())
        }

        DownloadError::Client(_) => (Kind::UrlInvalid, "That address cannot be fetched".into()),
        DownloadError::Fetch(FetchError::Range(_)) | DownloadError::Extent(_) => {
            (Kind::DownloadIntegrity, "The server's answer did not add up".into())
        }
    }
}

/// Windows tells us which of these it was; the taxonomy only has to agree.
fn from_io(error: &std::io::Error) -> (Kind, String) {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::StorageFull => (Kind::StorageInsufficientSpace, "Ran out of disk space".into()),
        ErrorKind::PermissionDenied => {
            (Kind::StoragePermissionDenied, "Windows would not allow writing there".into())
        }
        ErrorKind::NotFound | ErrorKind::NotADirectory => (
            Kind::StorageDestinationUnavailable,
            "The download folder is not there any more".into(),
        ),
        ErrorKind::ReadOnlyFilesystem => {
            (Kind::StoragePermissionDenied, "That drive is read-only".into())
        }
        _ => (Kind::DownloadInterrupted, "Writing to disk failed".into()),
    }
}

/// What the probe worked out, turned back into a cause.
///
/// [`ProbeOutcome::explain`] deliberately erases the status code on the way to
/// prose; this reads the outcome before that happens, so the code survives in
/// the summary where it is genuinely the shortest true answer.
fn from_probe(outcome: &ProbeOutcome) -> (Kind, String) {
    match outcome {
        ProbeOutcome::ReResolve => (Kind::UrlExpired, "Download link expired".into()),
        ProbeOutcome::NeedsNewUrl => {
            (Kind::HttpNotFound, "The file is no longer at that address".into())
        }
        // By the time this is reached the transport has already offered any
        // saved password, so there is nothing left to try automatically.
        ProbeOutcome::NeedsSignIn => (Kind::AuthRequired, "This needs a password".into()),
        ProbeOutcome::Throttled => {
            (Kind::ServerUnavailable, "The server asked us to slow down".into())
        }
        ProbeOutcome::Restart(RestartReason::UnexpectedStatus(code)) => from_status(*code),
        ProbeOutcome::Restart(RestartReason::RangeStartMismatch { .. }) => {
            (Kind::ServerRangesUnsupported, "The server sent the wrong part of the file".into())
        }
        ProbeOutcome::Restart(_) => {
            (Kind::DownloadIntegrity, "The server's answer did not make sense".into())
        }
        // The outcomes that mean the download can proceed are not failures,
        // and reaching here with one is a bug rather than a user's problem.
        _ => (Kind::Unclassified, "The download could not be started".into()),
    }
}

fn from_status(code: u16) -> (Kind, String) {
    match code {
        400 => (Kind::HttpBadRequest, "The server rejected the request".into()),
        401 => (Kind::AuthRequired, "This needs a password".into()),
        403 => (Kind::HttpForbidden, "The server refused access".into()),
        407 => (Kind::ProxyAuthRequired, "The proxy needs a password".into()),
        404 | 410 => (Kind::HttpNotFound, "The file is no longer at that address".into()),
        500..=599 => (Kind::HttpServerError, format!("Server error (HTTP {code})")),
        _ => (Kind::Unclassified, format!("The server refused the request (HTTP {code})")),
    }
}

/// As much of a message as belongs on one line of a list.
///
/// Used only where there is nothing better: an unclassified error still has to
/// say something, and the first sentence of it is the part most likely to be
/// the answer.
fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    let cut = trimmed.find(". ").map(|at| at + 1).unwrap_or(trimmed.len());
    let mut line = trimmed[..cut].trim_end_matches('.').to_owned();
    if line.chars().count() > 80 {
        line = line.chars().take(79).collect::<String>() + "\u{2026}";
    }
    line
}

/// Bytes as a person writes them.
///
/// Two decimals, unlike the rest of the program's one, because this number is
/// the whole summary: "10.21 GB more space required" is a figure to act on,
/// where "10.2 GB" in a list of sizes is a figure to glance at.
fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut power = 0;
    while value >= 1024.0 && power < UNITS.len() - 1 {
        value /= 1024.0;
        power += 1;
    }
    if power == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.2} {}", UNITS[power])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torrent_the_disk_has_no_room_for_says_so_and_stops() {
        let full = Failure::from_torrent(
            "error writing to file 0: There is not enough space on the disk. (os error 112)",
        );
        assert_eq!(full.kind, Kind::StorageInsufficientSpace);
        assert!(!full.transient && full.detail.contains("file 0"));
        assert!(Failure::from_torrent("no peers would talk to us").transient);
    }

    #[test]
    fn what_will_not_change_is_not_tried_for_ever() {
        let full = std::io::ErrorKind::StorageFull.into();
        let from = |cause| Failure::from_cause(&"what it said", cause);
        assert!(from(Cause::Passing).transient);
        for (cause, kind) in [
            (Cause::Final, Kind::Unclassified),
            (Cause::LoginRefused, Kind::HttpForbidden),
            (Cause::Missing, Kind::HttpNotFound),
            (Cause::Status(403), Kind::HttpForbidden),
            (Cause::Disk(&full), Kind::StorageInsufficientSpace),
        ] {
            let failure = from(cause);
            assert_eq!(failure.kind, kind);
            assert!(!failure.transient, "{kind:?}");
            assert_eq!(failure.detail, "what it said");
        }
        let busy = from(Cause::Status(503));
        assert!(busy.transient && busy.busy.is_some(), "asked again, and not for ever");
    }

    #[test]
    fn a_full_disk_reports_the_shortfall_and_not_the_two_numbers_it_came_from() {
        // The point of the whole module: 190.95 GB needed against 180.74 GB
        // free is one fact -- 10.21 GB -- and the reader should not have to
        // subtract to find it.
        let needed = 205_031_179_059;
        let available = 194_069_596_569;
        let error = DownloadError::Prealloc(PreallocError::InsufficientSpace {
            volume: "D:\\".into(),
            needed,
            available,
            headroom: 64 << 20,
        });
        let failure = Failure::from(error);

        assert_eq!(failure.kind, Kind::StorageInsufficientSpace);
        assert_eq!(failure.summary, "10.21 GB more space required");
        assert!(!failure.transient, "a full disk is not fixed by waiting");
        // The arithmetic's operands are not lost, only moved out of the way.
        assert!(failure.detail.contains("not enough space"));
    }

    #[test]
    fn a_tool_that_refused_is_not_asked_again() {
        // Found by running the real yt-dlp: an "Unsupported URL" came back
        // as transient, so the engine retried it, which respawned a 23 MB
        // program every few seconds to be told the same thing. The retry
        // loop cannot tell a verdict from a blip, so the classification
        // has to.
        let refused = Failure::from_tool("ERROR: Unsupported URL: https://example.invalid/page");
        assert!(!refused.transient, "a tool's refusal is a verdict, not a blip");
        assert!(refused.summary.contains("Unsupported URL"), "{}", refused.summary);

        // And the transport constructor still bets the other way, because
        // a link that went away may come back.
        assert!(Failure::from_transport("connection reset").transient);
    }

    #[test]
    fn the_summary_never_carries_the_detail_it_replaced() {
        let error = DownloadError::Prealloc(PreallocError::InsufficientSpace {
            volume: "D:\\".into(),
            needed: 1 << 40,
            available: 0,
            headroom: 0,
        });
        let failure = Failure::from(error);
        // A summary that is merely the first line of the long message is the
        // failure mode this module exists to prevent.
        assert!(failure.summary.len() < 40, "a summary is one short line: {}", failure.summary);
        assert!(failure.detail.len() > failure.summary.len());
    }

    #[test]
    fn a_status_code_survives_long_enough_to_be_classified() {
        // `ProbeOutcome::explain` erases the code on purpose. Classifying from
        // the outcome rather than from its prose is what keeps 403 and 404
        // apart, which decides whether a new address would help.
        let forbidden = Failure::from(DownloadError::Unusable(ProbeOutcome::Restart(
            RestartReason::UnexpectedStatus(403),
        )));
        let missing = Failure::from(DownloadError::Unusable(ProbeOutcome::NeedsNewUrl));
        let server = Failure::from(DownloadError::Unusable(ProbeOutcome::Restart(
            RestartReason::UnexpectedStatus(503),
        )));

        assert_eq!(forbidden.kind, Kind::HttpForbidden);
        assert_eq!(missing.kind, Kind::HttpNotFound);
        assert_eq!(server.kind, Kind::HttpServerError);
        assert!(forbidden.kind.wants_new_url());
        assert!(missing.kind.wants_new_url());
        assert!(!server.kind.wants_new_url(), "a 503 is fixed by waiting, not by a new link");
    }

    #[test]
    fn an_expired_link_is_told_apart_from_a_deleted_file() {
        // Both are "the server said no", and the right next step differs:
        // one is re-resolved automatically, the other needs the user.
        let expired = Failure::from(DownloadError::Unusable(ProbeOutcome::ReResolve));
        assert_eq!(expired.kind, Kind::UrlExpired);
        assert_eq!(expired.summary, "Download link expired");
    }

    #[test]
    fn a_denied_folder_is_a_storage_problem_and_not_a_mystery() {
        // Reached history as "I/O failed: Access is denied. (os error 5)",
        // which names the operation rather than the cause.
        let error = DownloadError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Access is denied. (os error 5)",
        ));
        let failure = Failure::from(error);
        assert_eq!(failure.kind, Kind::StoragePermissionDenied);
        assert_eq!(failure.summary, "Windows would not allow writing there");
    }

    #[test]
    fn a_password_prompt_is_not_a_forbidden_download() {
        // They arrive as adjacent status codes and mean opposite things to
        // whoever is looking at the list: one wants a password, the other
        // usually wants a fresh address. Sharing a kind would put the wrong
        // button on the card.
        assert_eq!(from_status(401).0, Kind::AuthRequired);
        assert_eq!(from_status(403).0, Kind::HttpForbidden);
        // And the proxy's own, which wants a password saved against the
        // proxy address rather than against the site.
        assert_eq!(from_status(407).0, Kind::ProxyAuthRequired);
        assert_eq!(
            from_probe(&ProbeOutcome::NeedsSignIn).0,
            Kind::AuthRequired,
            "and the probe's own outcome agrees with the bare status",
        );
    }

    #[test]
    fn every_kind_has_a_code_of_its_own() {
        // The code is written to the database and matched by the interface, so
        // two kinds sharing one would silently merge two rows' meanings.
        let kinds = [
            Kind::StorageInsufficientSpace,
            Kind::StoragePermissionDenied,
            Kind::StorageDestinationUnavailable,
            Kind::ServerRangesUnsupported,
            Kind::ServerUnavailable,
            Kind::ServerConnectionRefused,
            Kind::HttpBadRequest,
            Kind::HttpForbidden,
            Kind::HttpNotFound,
            Kind::HttpServerError,
            Kind::UrlExpired,
            Kind::UrlInvalid,
            Kind::UrlRedirectFailure,
            Kind::AuthRequired,
            Kind::ProxyAuthRequired,
            Kind::DownloadInterrupted,
            Kind::DownloadIntegrity,
            Kind::DownloadUnknownSize,
            Kind::Unclassified,
        ];
        let mut codes: Vec<&str> = kinds.iter().map(|kind| kind.code()).collect();
        codes.sort_unstable();
        let count = codes.len();
        codes.dedup();
        assert_eq!(codes.len(), count, "two kinds share a code");
        assert!(codes.iter().all(|code| code.contains('.')), "a code names its category");
    }

    #[test]
    fn a_page_is_something_yt_dlp_should_be_asked_about() {
        // The engine hands an address on by this code, so a page that stated
        // its length used to be refused as a server without ranges and never
        // reach yt-dlp at all.
        let failure = Failure::from(DownloadError::WebPage);
        assert_eq!(failure.kind, Kind::DownloadUnknownSize);
        assert!(!failure.transient);

        // And without a yt-dlp to ask, it says where one comes from.
        let told = failure.for_want_of_yt_dlp();
        assert!(told.summary.contains("yt-dlp"), "{}", told.summary);
        assert_eq!(told.kind, Kind::DownloadUnknownSize);
    }

    #[test]
    fn an_unclassified_error_still_says_something_short() {
        let long = "the writer refused the job because the generation had moved on. \
                    This is a long technical explanation that nobody reading a list wants.";
        let failure = Failure::from_transport(long);
        assert_eq!(failure.kind, Kind::Unclassified);
        assert!(failure.summary.chars().count() <= 80);
        assert!(!failure.summary.ends_with('.'));
        assert_eq!(failure.detail, long, "the whole thing is still kept");
    }
}
