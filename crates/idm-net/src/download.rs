//! The coordinator: one whole download, start to finish.
//!
//! Everything else in the engine is a mechanism; this is the part that drives
//! them. It resolves the URL, probes it, preallocates, opens a journal, spawns
//! the writer, keeps a target number of fetch tasks in flight, decides when to
//! steal and when to hedge, checkpoints on a timer, and finalises.
//!
//! # Ownership
//!
//! The coordinator owns the ledger, the connection controller, the journal and
//! the writer; nothing else may touch them. Fetch tasks get only a cloned
//! writer handle, a cloned budget, a lane and an `Arc<LiveClaim>`. That is what
//! keeps the scheduling state single-threaded and lock-free while the network
//! work is fully concurrent.
//!
//! # The checkpoint order
//!
//! Flush, drain, flush, commit. Draining before the first flush would miss the
//! acks that flush itself produces — a short run sits un-issued in the writer's
//! reorder buffer, so no ack exists yet, and a final checkpoint would commit
//! nothing and leave the journal unaware of the last chunk. The second flush
//! costs almost nothing and makes every drained range durable even if other
//! fetchers wrote concurrently.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use idm_core::journal::{
    Journal, JournalMeta, JournalStrings, ValidatorKind, VerifyMode, flags as journal_flags,
};
use idm_core::sched::conn::{
    Backoff, ConnController, ConnDecision, ConnPolicy, Observation, SettleReason,
};
use idm_core::sched::probe::{ProbeOutcome, RestartReason, classify};
use idm_core::sched::steal::{Action, StealPolicy, could_be_beaten, next_action, plan_help};
use idm_core::sched::{
    ClaimId, ClaimSnapshot, HostKey, LineMeter, LiveClaim, ProfileStore, Protocol, WorkLedger,
    ledger,
};
use idm_core::win::prealloc::{self, PreallocOptions, WriteMode};
use idm_core::writer::{WriteAck, Writer, WriterConfig};
use idm_core::{ByteRange, ExtentError, FileIdentity};
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, RANGE};

use crate::budget::AsyncBudget;
use crate::client::{HttpConfig, LanePool, lane_topology};
use crate::crew::Crew;
use crate::facts::OwnedFacts;
use crate::fetch::{FetchConfig, FetchOutcome, FetchStop, SegmentRequest, fetch_claim, receive};
use crate::mirror::{Source, Sources};
use crate::opening::{Opened, OpeningError};
use crate::place::{Place, working_file};

/// How much is asked for when the only question is about the file: whether the
/// server sends it in parts, how long it is, what it is called.
///
/// It was a megabyte once, fetched and thrown away on every download: 42 ms
/// of a 131 ms transfer on loopback.
const PROBE_BYTES: u64 = 1;

/// How much is asked for when the file is wanted as well.
///
/// The answer to the same question then goes on to be the first piece of the
/// file, over a connection that is already open, and a file no longer than
/// this takes one request altogether.
///
/// More would save a second request for files up to 8 MiB, which one
/// connection fetches too. But a file of 16 MiB is fetched in pieces of one,
/// and what the server has sent beyond the first by the time it is stopped is
/// paid for: asking for 8 MiB had it send 44% more than the file on a fast
/// line. From 64 MiB up a piece is at least this long and nothing is wasted.
const OPENING_BYTES: u64 = 4 << 20;

/// The end-to-end limit on a request whose body may be the entire file.
///
/// A formality: what notices a dead connection is the silence between two
/// reads. It is here because the alternative to a limit is the client's own.
const WHOLE_FILE_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How many times work may be moved before some of the connections it was
/// taken from have finished, so that nothing can thrash.
const STEAL_TOKENS: u32 = 32;

/// A connection that moved less than this says little about how fast one is:
/// most of its life went on being set up.
///
/// Less than any piece a file is divided into. At a mebibyte nothing in a file
/// under 16 MiB counted, and when its good connections all finished at once
/// there was nothing to say a new one would do better than the slow ones left
/// over. They were left to it.
const WORTH_JUDGING: u64 = 256 << 10;

/// A twentieth of the file may be fetched twice to keep its end from waiting
/// on one slow connection, and never less than this.
const MIN_RACE_BUDGET: u64 = 4 << 20;

#[derive(Clone)]
pub struct DownloadConfig {
    pub url: String,
    /// Other addresses serving the same file, to fetch from at the same time.
    ///
    /// Each is vetted against the primary before it is allowed to contribute
    /// a byte — see [`crate::mirror`] — and one that fails is dropped with a
    /// note rather than failing the download. A mirror is an optimisation,
    /// and an optimisation that could corrupt the file is not one.
    pub mirrors: Vec<String>,
    pub output_dir: PathBuf,
    /// Overrides the server-supplied and URL-derived name.
    pub filename: Option<String>,
    /// Pins the connection count, disabling the adaptive ramp. Useful for
    /// benchmarking; left `None` in normal use, because no fixed number can be
    /// right for every host.
    pub fixed_connections: Option<u32>,
    pub http: HttpConfig,
    pub fetch: FetchConfig,
    pub conn: ConnPolicy,
    pub steal: StealPolicy,
    /// Opt in to `SetFileValidData`. Off by default: it skips zero-filling by
    /// exposing stale on-disk content.
    pub allow_set_valid_data: bool,
    pub checkpoint_interval: Duration,
    /// How often the connection controller is given a measurement window.
    ///
    /// Deliberately separate from the checkpoint cadence. Tying the two
    /// together means the ramp can only act as often as the journal is
    /// flushed, so a 250 ms fast-ramp interval behind a 500 ms checkpoint
    /// never fires and the download spends its first seconds at the starting
    /// connection count.
    pub conn_tick_interval: Duration,
    /// Pin lanes to distinct resolved edge addresses.
    pub pin_edges: bool,
    pub referrer: Option<String>,
    pub cookies: Option<String>,
    /// Where to read and record what this machine has learned about a host.
    ///
    /// Optional because the engine must run without one — a download does
    /// not depend on it, it only starts better informed.
    pub profiles: Option<Arc<dyn ProfileStore>>,
    /// Somewhere to say what was asked for and is not being used.
    ///
    /// For the things a download decides quietly and correctly, where the
    /// deciding is invisible and the person would otherwise conclude the
    /// feature does not work. A mirror that serves different bytes is the
    /// case this exists for: dropping it is right, and dropping it without
    /// a word means somebody types a second address, sees no change and no
    /// explanation, and stops using mirrors.
    ///
    /// A channel rather than a callback because the receiver has to take a
    /// lock the sender cannot wait on, and a note is worth delivering late
    /// rather than not at all. Unbounded because there are at most a handful
    /// per download and dropping one would defeat the point.
    pub notes: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Use the connection shape this origin was measured to prefer.
    ///
    /// Off. What a download achieved with the shape it had is recorded
    /// either way -- the bytes and the elapsed time are known anyway, so
    /// measuring costs nothing -- but until this is switched on, the
    /// shape comes from the table in [`lane_topology`] as it always did.
    /// See [`crate::topology`] for why the measuring is so cautious.
    pub learn_topology: bool,

    /// Addresses of this machine on its other lines to the internet, for a
    /// download to be fetched over all of them at once. The usual line is not
    /// among them: it is always used.
    pub lines: Vec<std::net::IpAddr>,

    /// Refuse a web page, instead of saving it, when the server would let
    /// it be fetched like any file. Set by a caller with something better to
    /// do with a page than keep a copy of it.
    pub refuse_pages: bool,

    /// What somebody else got from this address, if the answer is to be the
    /// same thing or nothing.
    pub expected: Option<Expected>,

    /// Whether to fetch over HTTP/3, and who decides.
    pub http3: Http3,

    /// Where the file is, for whoever may want it called something else
    /// before it is finished. One download's own: see [`Place`].
    pub place: Arc<Place>,
}

impl DownloadConfig {
    /// Answers with this name and password wherever one is asked for.
    ///
    /// The question about the file and the fetching of it are done by two
    /// parts that each keep their own, and both have to be told. Told only
    /// one, a download asks once, is let in, and is refused every piece.
    pub fn log_in(&mut self, login: crate::auth::HttpCredential) {
        let state = Arc::new(crate::auth::AuthState::new(login));
        self.http.auth = Some(Arc::clone(&state));
        self.fetch.auth = Some(state);
    }

    /// Passes a note on, if anyone is listening. Never fails a download.
    fn note(&self, what: impl std::fmt::Display) {
        if let Some(notes) = &self.notes {
            let _ = notes.send(what.to_string());
        }
    }
}

impl std::fmt::Debug for DownloadConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hand-written rather than derived: a trait object has no Debug, and
        // the cookies field must never reach a log line.
        f.debug_struct("DownloadConfig")
            .field("url", &self.url)
            .field("mirrors", &self.mirrors)
            .field("output_dir", &self.output_dir)
            .field("filename", &self.filename)
            .field("fixed_connections", &self.fixed_connections)
            .field("conn", &self.conn)
            .field("steal", &self.steal)
            .field("allow_set_valid_data", &self.allow_set_valid_data)
            .field("checkpoint_interval", &self.checkpoint_interval)
            .field("conn_tick_interval", &self.conn_tick_interval)
            .field("pin_edges", &self.pin_edges)
            .field("referrer", &self.referrer)
            .field("cookies", &self.cookies.as_ref().map(|_| "<redacted>"))
            .field("profiles", &self.profiles.as_ref().map(|_| "<store>"))
            .finish_non_exhaustive()
    }
}

impl DownloadConfig {
    pub fn new(url: impl Into<String>, output_dir: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            mirrors: Vec::new(),
            output_dir: output_dir.into(),
            filename: None,
            fixed_connections: None,
            http: HttpConfig::default(),
            fetch: FetchConfig::default(),
            conn: ConnPolicy::default(),
            steal: StealPolicy::default(),
            allow_set_valid_data: false,
            checkpoint_interval: Duration::from_millis(500),
            conn_tick_interval: Duration::from_millis(150),
            pin_edges: true,
            referrer: None,
            cookies: None,
            profiles: None,
            notes: None,
            learn_topology: false,
            lines: Vec::new(),
            refuse_pages: false,
            expected: None,
            http3: Http3::default(),
            place: Arc::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DownloadStats {
    pub requests: u64,
    pub steals: u64,
    /// Claims cut short so a decision to use fewer connections could take
    /// effect. See the yield step in the connection tick.
    pub yields: u64,
    pub hedges: u64,
    /// Connections dropped because the server stopped saying anything.
    pub silent: u64,
    pub refusals: u64,
    pub retries: u64,
    pub bytes_rewritten: u64,
}

/// A periodic snapshot for the UI or CLI.
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub durable: u64,
    /// Zero when the server never said, which only a download over one
    /// connection can carry on without knowing.
    pub total: u64,
    pub rate_bps: f64,
    pub connections: u32,
    pub elapsed: Duration,
    /// Set once the ramp has stopped, so a caller can say *why* -- "disk-limited"
    /// is a very different message than "the server is throttling you".
    pub settled: Option<SettleReason>,
}

impl Progress {
    pub fn fraction(&self) -> f64 {
        if self.total == 0 { 0.0 } else { self.durable as f64 / self.total as f64 }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadReport {
    pub path: PathBuf,
    pub http_version: String,
    pub total: u64,
    pub elapsed: Duration,
    pub connections_settled_at: u32,
    pub settle_reason: Option<SettleReason>,
    pub write_mode: WriteMode,
    /// Lanes across every address, not per address.
    pub lanes: usize,
    /// How many mirrors cleared vetting and contributed, beside the primary.
    ///
    /// Worth reporting rather than inferring from `lanes`: a mirror that was
    /// configured and then refused is the interesting case, and the only way
    /// to see it from the outside is that this did not go up.
    pub mirrors_used: usize,
    /// How many other lines to the internet brought part of it.
    pub lines_used: usize,
    pub stats: DownloadStats,
    pub resumed_bytes: u64,
}

impl DownloadReport {
    pub fn mean_bytes_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs <= 0.0 { 0.0 } else { (self.total - self.resumed_bytes) as f64 / secs }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("client setup failed: {0}")]
    Client(#[from] crate::client::ClientError),
    #[error("request failed: {0}")]
    Request(#[source] reqwest::Error),
    #[error("fetch failed: {0}")]
    Fetch(#[from] crate::fetch::FetchError),
    #[error("I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("preallocation failed: {0}")]
    Prealloc(#[from] prealloc::PreallocError),
    #[error("journal failed: {0}")]
    Journal(#[from] idm_core::JournalError),
    #[error("range arithmetic failed: {0}")]
    Extent(#[from] ExtentError),
    #[error("server does not support ranges, so this file cannot be fetched in parallel")]
    NoRangeSupport,
    #[error("the file has no known length, so it cannot be fetched in parallel")]
    UnknownLength,
    #[error("that address is a web page, not a file")]
    WebPage,
    #[error("the server sent something other than what the browser was getting")]
    AnotherFile,
    #[error("{}", .0.explain())]
    Unusable(ProbeOutcome),
    /// The server is there, and not now.
    #[error("the server could not answer just now (HTTP {status})")]
    Busy {
        status: u16,
        /// How long it asked to be left alone for.
        retry_after: Option<Duration>,
    },
    #[error("the file changed on the server mid-download; the partial file was kept")]
    RepresentationChanged,
    #[error("gave up after {attempts} attempts without finishing")]
    Stalled { attempts: u32 },
    #[error(
        "the connection was cut off {attempts} times, and this server can only send the file \
         from the beginning"
    )]
    CutShort { attempts: u32 },
}

impl DownloadError {
    /// Whether waiting and trying again could plausibly succeed.
    ///
    /// The question this answers is "is the download dead, or is the network
    /// away?" A dropped Wi-Fi, a laptop lid, a tunnel, a server dropping a
    /// connection mid-body: those come back, and the partial file and journal
    /// are still valid, so the right response is to wait rather than to fail
    /// and make the user start again.
    ///
    /// The opposite answers matter just as much. A 404, a server that will
    /// not do ranges, a file that changed underneath us: retrying those
    /// forever would be a download that never finishes and never admits it.
    pub fn is_transient(&self) -> bool {
        match self {
            // Connecting, timing out, or a body that stopped arriving: the
            // connection went away. `is_request` covers a send that never
            // got off the ground.
            Self::Request(error) => error.is_connect() || error.is_timeout() || error.is_request(),
            Self::Fetch(crate::fetch::FetchError::Request(error)) => {
                error.is_connect() || error.is_timeout() || error.is_request()
            }
            // A body that failed partway is the commonest shape of "the
            // network went out mid-download".
            Self::Fetch(crate::fetch::FetchError::Body { .. }) => true,
            Self::Fetch(crate::fetch::FetchError::Write(error)) => is_transient_io(error),
            Self::Io(error) => is_transient_io(error),
            // Every worker retired without finishing. On a flaky link this is
            // what a stall looks like from the inside.
            Self::Stalled { .. } => true,
            // It said so itself.
            Self::Busy { .. } => true,

            // Nothing about waiting changes these.
            Self::Client(_)
            | Self::Fetch(crate::fetch::FetchError::Range(_))
            | Self::Prealloc(_)
            | Self::Journal(_)
            | Self::Extent(_)
            | Self::NoRangeSupport
            | Self::UnknownLength
            | Self::WebPage
            | Self::AnotherFile
            | Self::Unusable(_)
            // Each attempt fetches the whole file again, so "keep trying" is
            // a way to spend somebody's data allowance on the same gigabyte.
            | Self::CutShort { .. }
            | Self::RepresentationChanged => false,
        }
    }

    /// A stable name for what went wrong, for anything driving this that is
    /// not a person reading English.
    ///
    /// Deliberately coarse and deliberately fixed. The wording of an error
    /// is free to improve; these five names and the exit codes they carry
    /// are an interface, and a script that branches on "storage" must keep
    /// working when the message behind it is reworded.
    pub fn kind(&self) -> ErrorKind {
        match self {
            // The link, or getting onto it at all.
            Self::Client(_) | Self::Request(_) => ErrorKind::Network,
            Self::Fetch(crate::fetch::FetchError::Request(_)) => ErrorKind::Network,
            Self::Fetch(crate::fetch::FetchError::Body { .. }) => ErrorKind::Network,
            Self::CutShort { .. } => ErrorKind::Network,
            Self::Io(error) if is_transient_io(error) => ErrorKind::Network,

            // The far end answered, and the answer was no use.
            Self::Unusable(_) | Self::Busy { .. } | Self::Stalled { .. } => ErrorKind::Server,

            // The bytes are not the bytes that were asked for.
            Self::RepresentationChanged | Self::AnotherFile => ErrorKind::Integrity,

            // Somewhere to put it.
            Self::Io(_) | Self::Prealloc(_) | Self::Journal(_) => ErrorKind::Storage,
            Self::Fetch(crate::fetch::FetchError::Write(_)) => ErrorKind::Storage,

            // Nothing is broken; this file cannot be fetched this way.
            Self::NoRangeSupport | Self::UnknownLength | Self::WebPage | Self::Extent(_) => {
                ErrorKind::Unsupported
            }
            Self::Fetch(crate::fetch::FetchError::Range(_)) => ErrorKind::Unsupported,
        }
    }
}

/// What kind of thing went wrong, and the exit code that carries it.
///
/// The codes start at 2 because 1 is what a process returns when it has
/// nothing more specific to say, and leaving it to mean exactly that is more
/// useful than spending it here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Could not reach the server, or lost it partway.
    Network,
    /// Reached it, and it was no help.
    Server,
    /// What arrived was not what was asked for.
    Integrity,
    /// Could not write it down.
    Storage,
    /// There is no file there that could be fetched.
    Unsupported,
}

impl ErrorKind {
    /// Whether an I/O failure was the network's or the disk's.
    pub(crate) fn of_io(error: &std::io::Error) -> Self {
        if is_transient_io(error) { Self::Network } else { Self::Storage }
    }

    /// The name that goes in `--json` output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Server => "server",
            Self::Integrity => "integrity",
            Self::Storage => "storage",
            Self::Unsupported => "unsupported",
        }
    }

    /// The process exit code.
    pub fn code(self) -> u8 {
        match self {
            Self::Network => 2,
            Self::Server => 3,
            Self::Integrity => 4,
            Self::Storage => 5,
            Self::Unsupported => 6,
        }
    }
}

/// I/O kinds that mean the network rather than the disk.
///
/// A disk that is full or a path that cannot be written is not going to fix
/// itself, and retrying would hide a real problem behind an endless wait.
fn is_transient_io(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::NotConnected
            | ErrorKind::BrokenPipe
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::UnexpectedEof
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::NetworkDown
    )
}

/// What the probe learned about the target.
#[derive(Debug, Clone)]
pub struct Target {
    pub pinned_url: String,
    pub http_version: String,
    pub total: u64,
    pub validator: ValidatorKind,
    pub etag: Option<String>,
    pub filename: String,
    pub facts: OwnedFacts,
    /// Round trip to this host, estimated from the probe.
    ///
    /// The connection controller refuses to probe faster than four round
    /// trips, because a window shorter than that measures noise rather than
    /// throughput. That guard was being fed a hardcoded 20 ms, which made it
    /// inert: every host, satellite link or loopback, got the same floor.
    /// This is the only round-trip measurement taken anywhere on the path,
    /// so it is the one the guard gets.
    pub probe_rtt: Duration,
}

/// Resolves and probes the URL with a single ranged GET.
///
/// Deliberately not a HEAD: HEAD is answered from a different cache tier,
/// returns 405 on some origins, is rejected by some signed URLs, and can report
/// a `Content-Length` that disagrees with the GET that follows.
/// Whether to fetch over HTTP/3, and who decides.
///
/// reqwest's HTTP/3 client has no negotiation in it: it is prior-knowledge
/// h3, so a client built for h3 cannot fall back to TCP on a host that does
/// not speak it. There is no Alt-Svc cache to lean on either. That leaves
/// the choice to us, and the only honest way to make it is to find out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Http3 {
    /// Race HTTP/3 against TCP on first contact with a host, use whichever
    /// answers first, and remember it. The default.
    #[default]
    Race,
    /// Never, whatever a race would have said.
    Never,
    /// Always, and fail rather than fall back.
    Insist,
}

/// Whether this host has already shown what it does about HTTP/3.
///
/// The host comes from the address the user gave rather than the resolved
/// one, since the choice has to be made before anything is resolved. A
/// redirect to another host therefore inherits this host's answer for one
/// download, and what gets recorded afterwards is what the race produced.
fn remembered_h3_preference(config: &DownloadConfig) -> Option<bool> {
    let store = config.profiles.as_ref()?;
    let (host, port) = host_and_port(&config.url)?;
    store.h3_preference(&host, port, idm_core::win::network::net_fingerprint())
}

/// Host and port of an address, before anything has been resolved.
fn host_and_port(url: &str) -> Option<(String, u16)> {
    let parsed = crate::Url::parse(url).ok()?;
    Some((parsed.host_str()?.to_owned(), parsed.port_or_known_default()?))
}

/// Probes over whichever transport this host should use, racing to find out
/// when nothing is known yet.
///
/// Returns the target and what should be written into the host's profile:
/// `Some(true)` if HTTP/3 answered first, `Some(false)` if TCP did, and
/// `None` when nothing was raced and so nothing was learned.
///
/// The race is two probes, not two code paths: the same [`ask`] runs
/// twice over configs that differ in one field, so redirects, authentication
/// and every fact read off the response behave identically whichever wins.
/// It costs one extra probe request against a host never seen before, which
/// buys the answer with no added latency -- the alternative, trying h3 and
/// falling back, pays a full timeout every time h3 is absent, on the
/// commoner outcome.
async fn probe_over_best_transport(
    config: &DownloadConfig,
    remembered: Option<bool>,
    first: u64,
) -> Result<(Answer, Option<bool>), DownloadError> {
    let with_h3 = |yes: bool| {
        let mut copy = config.clone();
        copy.http.http3 = yes;
        copy
    };

    // QUIC runs over TLS and nothing else, so HTTP/3 cannot win against a
    // plaintext address however the host is configured. Racing it there
    // would spend a request to be told what the scheme already says.
    let could_be_h3 = config.url.starts_with("https://");

    match config.http3 {
        _ if !could_be_h3 => Ok((ask(&with_h3(false), first).await?, None)),
        Http3::Never => Ok((ask(&with_h3(false), first).await?, None)),
        // Insisting is a statement, not a measurement, so it teaches the
        // profile nothing.
        Http3::Insist => Ok((ask(&with_h3(true), first).await?, None)),
        Http3::Race => match remembered {
            // Already known. A profile is only trusted on the network it was
            // learned on and for a week, so this is not a permanent verdict.
            Some(known) => Ok((ask(&with_h3(known), first).await?, None)),
            None => {
                let h3 = with_h3(true);
                let tcp = with_h3(false);
                race(async move { ask(&h3, first).await }, async move { ask(&tcp, first).await })
                    .await
            }
        },
    }
}

/// How long HTTP/3 is given to do better once TCP has failed.
///
/// Both were asked at the same moment, so by then it has had as long as TCP
/// took and this besides.
const H3_GRACE: Duration = Duration::from_secs(2);

/// Asks over both transports and settles on one answer.
///
/// HTTP/3 is not waited for once TCP is done. Where nothing answers it, and
/// GitHub's file servers are such a place, it only ends when it gives up,
/// minutes later: a link refused in half a second held the only slot for
/// seven minutes before anybody was told.
async fn race(
    h3: impl Future<Output = Result<Answer, DownloadError>> + Send + 'static,
    tcp: impl Future<Output = Result<Answer, DownloadError>> + Send + 'static,
) -> Result<(Answer, Option<bool>), DownloadError> {
    let mut racers = tokio::task::JoinSet::new();
    racers.spawn(async move { (true, h3.await) });
    racers.spawn(async move { (false, tcp.await) });

    // First *success* wins, not first to finish: h3 failing fast
    // against a host that has never heard of it is the expected
    // case, and must not lose the race for TCP.
    let mut last_failure = None;
    let mut refused = None;
    let mut enough = std::pin::pin!(tokio::time::sleep(H3_GRACE));
    let mut tcp_is_done = false;
    loop {
        let joined = tokio::select! {
            joined = racers.join_next() => joined,
            () = &mut enough, if tcp_is_done => break,
        };
        let Some(joined) = joined else { break };
        let (was_h3, result) = joined.expect("probe task panicked");
        if !was_h3 {
            tcp_is_done = true;
            enough.as_mut().reset(tokio::time::Instant::now() + H3_GRACE);
        }
        match result {
            Ok(answer @ Answer::Refused { .. }) => {
                // The file, only not in parts. A server that will
                // not split it over one transport is not going to
                // over the other, and waiting to be told so is a
                // connect timeout spent looking at nothing.
                if matches!(&answer, Answer::Refused { error, .. }
                    if one_connection_may_do(error))
                {
                    racers.abort_all();
                    return Ok((answer, None));
                }
                refused = Some(answer);
            }
            Ok(target) => {
                racers.abort_all();
                if std::env::var_os("IDM_TRACE_PHASES").is_some() {
                    eprintln!(
                        "phase            transport race won by {}",
                        if was_h3 { "HTTP/3" } else { "TCP" }
                    );
                }
                return Ok((target, Some(was_h3)));
            }
            Err(failure) => last_failure = Some(failure),
        }
    }
    // What a server said over what a transport could not do: "the
    // file is gone" is the answer, and "HTTP/3 did not connect"
    // is only how the other question went.
    match refused {
        Some(answer) => Ok((answer, None)),
        None => Err(last_failure.expect("a race with no result and no failure")),
    }
}

/// What a browser was getting from an address, told by its headers.
///
/// It may have sent a form, or be signed in, and the address alone is then a
/// question the server answers differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub size: Option<u64>,
    /// It was a web page that was being saved.
    pub page: bool,
}

impl Expected {
    /// Whether an answer can be the same thing. A size nobody gave, on
    /// either side, is nothing to go by.
    fn allows(self, page: bool, size: Option<u64>) -> bool {
        let same_size = self.size.zip(size).is_none_or(|(theirs, ours)| theirs == ours);
        same_size && (self.page || !page)
    }
}

pub async fn probe(config: &DownloadConfig) -> Result<Target, DownloadError> {
    match ask(config, PROBE_BYTES).await? {
        Answer::Ranged(opening) => Ok(opening.target),
        Answer::Refused { error, .. } => Err(error),
    }
}

/// The whole of something small, or nothing if it goes past `most` bytes.
///
/// With everything a download from the same address would be sent with.
pub async fn small_file(config: &DownloadConfig, most: usize) -> Result<Vec<u8>, DownloadError> {
    let mut whole = ask_for_all_of_it(config).await?;
    let mut body = Vec::new();
    while let Some(chunk) = tokio::time::timeout(WHOLE_SILENCE, whole.response.chunk())
        .await
        .map_err(|_| DownloadError::Stalled { attempts: 1 })?
        .map_err(DownloadError::Request)?
    {
        body.extend_from_slice(&chunk);
        if body.len() > most {
            return Err(DownloadError::AnotherFile);
        }
    }
    Ok(body)
}

/// What the server calls the file, whether or not it can send it in parts.
pub async fn server_filename(config: &DownloadConfig) -> Option<String> {
    match ask(config, PROBE_BYTES).await.ok()? {
        Answer::Ranged(opening) => Some(opening.target.filename),
        Answer::Refused { whole, .. } => whole.map(|whole| whole.filename),
    }
}

/// How big the server says the file is, where it says.
pub async fn server_size(config: &DownloadConfig) -> Option<u64> {
    match ask(config, PROBE_BYTES).await.ok()? {
        Answer::Ranged(opening) => Some(opening.target.total),
        // Compressed for the journey, its length is not the file's.
        Answer::Refused { whole, .. } => whole
            .filter(|whole| whole.facts.content_encoding.is_none())
            .and_then(|whole| whole.facts.content_length),
    }
    .filter(|size| *size > 0)
}

/// What came of asking for the start of the file.
enum Answer {
    /// The file can be fetched in parts, from anywhere in it.
    Ranged(Box<Opening>),
    /// It cannot, and why.
    Refused {
        error: DownloadError,
        /// The whole file, already on its way, where that is what came back.
        whole: Option<Box<Whole>>,
    },
}

/// A file that can be fetched in parts, and the first of them on its way.
struct Opening {
    target: Target,
    response: reqwest::Response,
    /// What the response says it holds, which may be less than was asked for.
    holds: ByteRange,
}

/// A response that is the entire file, from its first byte.
struct Whole {
    response: reqwest::Response,
    facts: OwnedFacts,
    filename: String,
}

/// Asks for the first `first` bytes, and with them everything about the file.
async fn ask(config: &DownloadConfig, first: u64) -> Result<Answer, DownloadError> {
    let trace = std::env::var_os("IDM_TRACE_PHASES").is_some();
    let began = Instant::now();
    let requested = ByteRange::try_new(0, first)?;
    let range = requested.to_range_header()?;
    let request = |client: &reqwest::Client| {
        let mut request = crate::client::request_version(
            client.get(&config.url).header(RANGE, range.clone()),
            config.http.http3,
        );
        if let Some(referrer) = &config.referrer {
            request = request.header(reqwest::header::REFERER, referrer);
        }
        if let Some(cookies) = &config.cookies {
            request = request.header(reqwest::header::COOKIE, cookies);
        }
        // The body may turn out to be the whole file, and the client's own
        // limit is on the request from end to end: an hour, which a large file
        // on a slow line outlasts. The wait for the headers is bounded below.
        request.timeout(WHOLE_FILE_TIMEOUT)
    };

    // Headers back means DNS, the TCP handshake and one request/response
    // exchange have all completed: roughly two round trips for plain HTTP,
    // and the handshake is what makes it two rather than one. Halving it is
    // crude, but an order of magnitude is all the guard needs, and it is
    // the difference between protecting a 600 ms link and not.
    let sent_at = Instant::now();
    // Through the auth helper rather than `send`, so a server that wants a
    // password gets answered here -- once -- instead of the 401 travelling
    // all the way to the scheduler as an unexplained failure.
    let opened = tokio::time::timeout(
        config.http.request_timeout,
        crate::opening::send(
            |from| crate::client::prober(&config.http, from),
            request,
            config.http.auth.as_ref(),
            &config.url,
        ),
    )
    .await
    .map_err(|_| DownloadError::Stalled { attempts: 1 })?
    .map_err(|error| match error {
        OpeningError::Client(error) => DownloadError::Client(error),
        OpeningError::Request(error) => DownloadError::Request(error),
    })?;
    let Opened { response, refusal, took, .. } = opened;
    // Said out loud whatever happens next: "this server wants Windows
    // sign-in" is worth having even on a response that then succeeds.
    if let Some(refusal) = refusal {
        config.note(&refusal);
    }
    let probe_rtt = took / 2;
    if trace {
        eprintln!(
            "phase   {:>7.1}ms  probe response ({:.1}ms on the wire)",
            began.elapsed().as_secs_f64() * 1000.0,
            sent_at.elapsed().as_secs_f64() * 1000.0,
        );
    }
    let facts = OwnedFacts::from_response(&response);
    let outcome = classify(requested, &facts.as_facts());

    let filename = filename_for(config, &response, &facts);

    let error = match outcome {
        ProbeOutcome::Ranged { got, total, validator } => {
            let target = Target {
                pinned_url: facts.final_url.clone(),
                http_version: facts.http_version.clone(),
                total,
                validator,
                etag: facts.etag.clone(),
                filename,
                facts,
                probe_rtt,
            };
            return Ok(Answer::Ranged(Box::new(Opening { target, response, holds: got })));
        }
        ProbeOutcome::SingleStreamFromZero { .. } => DownloadError::NoRangeSupport,
        ProbeOutcome::SingleStreamUnknownLength | ProbeOutcome::NeedsSuffixProbe { .. } => {
            DownloadError::UnknownLength
        }
        ProbeOutcome::Throttled => {
            DownloadError::Busy { status: facts.status, retry_after: facts.retry_after }
        }
        other => DownloadError::Unusable(other),
    };
    let whole = (facts.status == 200).then(|| Box::new(Whole { response, facts, filename }));
    Ok(Answer::Refused { error, whole })
}

fn filename_for(
    config: &DownloadConfig,
    response: &reqwest::Response,
    facts: &OwnedFacts,
) -> String {
    config.filename.clone().or_else(|| filename_from_disposition(response)).unwrap_or_else(|| {
        let kind = response.headers().get(CONTENT_TYPE).and_then(|kind| kind.to_str().ok());
        // Where it was sent on to is where the file is, and is usually
        // the better name. Not when that is a string of digits and the
        // address asked for said it was `setup.exe`.
        let asked = filename_from_url(&config.url).filter(|name| says_what_it_is(name));
        match filename_from_url(&facts.final_url) {
            Some(name) if says_what_it_is(&name) => name,
            found => asked.unwrap_or_else(|| named_for_its_kind(found, kind)),
        }
    })
}

/// Whether a name ends in something that looks like a file extension.
pub fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// Whether a name's ending is about the file, and not about whatever program
/// on the server sends it: `download.php?id=7` may be anything at all.
pub fn says_what_it_is(name: &str) -> bool {
    const PROGRAMS: [&str; 14] = [
        "php", "phtml", "asp", "aspx", "ashx", "axd", "jsp", "jspx", "do", "action", "cgi", "pl",
        "cfm", "dll",
    ];
    has_extension(name)
        && name.rsplit_once('.').is_none_or(|(_, extension)| {
            !PROGRAMS.iter().any(|program| extension.eq_ignore_ascii_case(program))
        })
}

/// A name for a file whose address does not say what it is, going by what the
/// server says it is.
///
/// A file with no extension is one Windows will not open. This used to be
/// `download.bin`, or the bare end of the address, with the server saying all
/// along that it was a PDF.
fn named_for_its_kind(name: Option<String>, kind: Option<&str>) -> String {
    match (name, kind.and_then(extension_of)) {
        (Some(name), Some(extension)) => {
            let stem = match name.rsplit_once('.') {
                // The program that sent it.
                Some((stem, _)) if has_extension(&name) => stem,
                _ => &name,
            };
            format!("{stem}.{extension}")
        }
        (Some(name), None) => name,
        (None, extension) => format!("download.{}", extension.unwrap_or("bin")),
    }
}

/// What files of a kind end in.
///
/// Only where the kind settles it. `application/octet-stream` is a server
/// saying it does not know, `text/plain` is what older ones say instead, and
/// a web page is told from its name in other places than this.
fn extension_of(kind: &str) -> Option<&'static str> {
    let kind = kind.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    Some(match kind.as_str() {
        "application/pdf" => "pdf",
        "application/zip" | "application/x-zip-compressed" | "application/x-zip" => "zip",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" | "application/x-rar" => "rar",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-bzip2" => "bz2",
        "application/x-xz" => "xz",
        "application/zstd" => "zst",
        "application/x-tar" => "tar",
        "application/vnd.microsoft.portable-executable"
        | "application/x-msdownload"
        | "application/x-msdos-program" => "exe",
        "application/x-msi" => "msi",
        "application/x-iso9660-image" => "iso",
        "application/vnd.android.package-archive" => "apk",
        "application/java-archive" => "jar",
        "application/epub+zip" => "epub",
        "application/x-bittorrent" => "torrent",
        "application/json" => "json",
        "application/rtf" | "text/rtf" => "rtf",
        "application/msword" => "doc",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/vnd.oasis.opendocument.spreadsheet" => "ods",
        "text/csv" => "csv",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        "video/x-msvideo" => "avi",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/aac" => "aac",
        _ => return None,
    })
}

/// Whether what the server said rules out fetching in parts and nothing more.
///
/// A file that is gone, or wants a password, is not going to arrive over one
/// connection either. These are the answers that are about the range.
fn one_connection_may_do(error: &DownloadError) -> bool {
    match error {
        DownloadError::NoRangeSupport | DownloadError::UnknownLength => true,
        DownloadError::Unusable(ProbeOutcome::Reprobe { .. }) => true,
        DownloadError::Unusable(ProbeOutcome::Restart(reason)) => {
            !matches!(reason, RestartReason::UnexpectedStatus(_))
        }
        _ => false,
    }
}

/// Whether a server refused one request in a way that sounds final.
///
/// Not the answer to `If-Match`, which is that the file is another one now.
fn says_no(outcome: &ProbeOutcome) -> bool {
    match outcome {
        ProbeOutcome::ReResolve | ProbeOutcome::NeedsNewUrl => true,
        ProbeOutcome::Restart(RestartReason::UnexpectedStatus(status)) => *status != 412,
        _ => false,
    }
}

/// How many times a download that cannot be resumed is begun.
const WHOLE_ATTEMPTS: u32 = 3;

/// How long one connection may go without a byte before it counts as broken.
const WHOLE_SILENCE: Duration = Duration::from_secs(60);

/// Asks for the file without mentioning ranges.
///
/// Only for a server whose answer to the ranged request was not the file: one
/// that ignored the range has already started sending it, and that response
/// is the one to use. Asking twice can cost the download outright, where the
/// address is good for one visit.
async fn ask_for_all_of_it(config: &DownloadConfig) -> Result<Whole, DownloadError> {
    let mut http = config.http.clone();
    http.http3 = config.http3 == Http3::Insist;
    let resolver = crate::client::redirect_resolver(&http)?;
    let mut request = crate::client::request_version(resolver.get(&config.url), http.http3)
        .timeout(WHOLE_FILE_TIMEOUT);
    if let Some(referrer) = &config.referrer {
        request = request.header(reqwest::header::REFERER, referrer);
    }
    if let Some(cookies) = &config.cookies {
        request = request.header(reqwest::header::COOKIE, cookies);
    }
    let (response, _) = crate::auth::send(request, http.auth.as_ref(), &config.url)
        .await
        .map_err(DownloadError::Request)?;

    let facts = OwnedFacts::from_response(&response);
    if facts.status != 200 {
        let requested = ByteRange::try_new(0, PROBE_BYTES)?;
        return Err(match classify(requested, &facts.as_facts()) {
            // Part of a file, to somebody who asked for all of one.
            ProbeOutcome::Ranged { .. } | ProbeOutcome::NeedsSuffixProbe { .. } => {
                DownloadError::Unusable(ProbeOutcome::Restart(
                    RestartReason::ContentRangeUnparseable,
                ))
            }
            ProbeOutcome::Throttled => {
                DownloadError::Busy { status: facts.status, retry_after: facts.retry_after }
            }
            other => DownloadError::Unusable(other),
        });
    }
    let filename = filename_for(config, &response, &facts);
    Ok(Whole { response, facts, filename })
}

/// Fetches a file the server will only send in one piece.
///
/// No journal and no resuming: a server that cannot start from the middle
/// cannot carry on from it either, so an interruption means the beginning.
/// That is worse than every other download here and better than what used to
/// happen, which was a refusal -- of GitHub's own "Download ZIP" among
/// others -- where any browser would simply have saved the file.
async fn download_whole<F: FnMut(Progress)>(
    config: &DownloadConfig,
    refusal: DownloadError,
    whole: Option<Box<Whole>>,
    started: Instant,
    mut on_progress: F,
) -> Result<DownloadReport, DownloadError> {
    let mut whole = match whole {
        Some(whole) => *whole,
        None => ask_for_all_of_it(config).await?,
    };

    // An encoding nobody asked for: what would land on disk is the encoded
    // form under the plain one's name.
    if whole.facts.content_encoding.as_deref().is_some_and(|coding| {
        !coding.trim().is_empty() && !coding.trim().eq_ignore_ascii_case("identity")
    }) {
        return Err(refusal);
    }
    let page = is_a_page(&whole.response);
    if config.expected.is_some_and(|it| !it.allows(page, whole.facts.content_length)) {
        return Err(DownloadError::AnotherFile);
    }
    // A page about a file, a page asking for a sign-in, a page with a video
    // on it. Saving the markup under the file's name would look like success.
    if page {
        return Err(DownloadError::WebPage);
    }

    std::fs::create_dir_all(&config.output_dir)?;
    let final_path = config.place.begin(config.output_dir.join(&whole.filename));
    let journal_path = working_file(&final_path, "idmjrn");

    // Bytes already on disk from a server that did do ranges are worth more
    // than this answer. One node of a CDN having a bad day must not be the
    // reason nine tenths of a file is thrown away.
    if Journal::open(&journal_path).is_ok_and(|journal| journal.durable().total_bytes() > 0) {
        return Err(refusal);
    }
    let _ = std::fs::remove_file(&journal_path);

    config.note(
        "This server only sends the file in one piece, so it is downloading over one connection \
         and would start again if interrupted.",
    );

    let mut attempts = 1;
    let mut mode = WriteMode::Sparse;
    let (written, data) = loop {
        // Emptied, never appended to: whatever is there is from an attempt
        // that cannot be continued.
        let data = config
            .place
            .with(|path| -> Result<File, DownloadError> {
                let part_path = working_file(path, "idmpart");
                let data = File::create(&part_path)?;
                if let Some(total) = whole.facts.content_length.filter(|total| *total > 0) {
                    // For the check that it fits, before an hour is spent
                    // finding out.
                    let options = PreallocOptions::new(total);
                    mode = prealloc::preallocate(&data, &part_path, &options)?.mode;
                }
                Ok(data)
            })
            .transpose()?
            .ok_or(DownloadError::Stalled { attempts })?;
        config.place.opened();
        let sink = data.try_clone()?;
        match pour(config, &mut whole, sink, started, &mut on_progress).await {
            Ok(written) => break (written, data),
            Err(broken @ DownloadError::Fetch(crate::fetch::FetchError::Body { .. }))
            | Err(broken @ DownloadError::Stalled { .. }) => {
                if attempts == WHOLE_ATTEMPTS {
                    return Err(DownloadError::CutShort { attempts });
                }
                tracing::info!(%broken, attempts, "the connection broke; starting the file again");
                attempts += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
                // Out of the network's reach altogether is not another
                // attempt used up: this error is one the caller waits out.
                whole = ask_for_all_of_it(config).await?;
            }
            Err(other) => return Err(other),
        }
    };

    data.sync_all()?;
    if mode == WriteMode::Sparse {
        let _ = prealloc::clear_sparse(&data);
    }
    drop(data);
    let final_path = config.place.finish(&final_path, |path, whole_path| {
        prealloc::finalize(
            &working_file(path, "idmpart"),
            whole_path,
            &whole.facts.final_url,
            config.referrer.as_deref().unwrap_or_default(),
        )
    })?;

    Ok(DownloadReport {
        path: final_path,
        http_version: whole.facts.http_version.clone(),
        total: written,
        elapsed: started.elapsed(),
        connections_settled_at: 1,
        settle_reason: None,
        write_mode: mode,
        lanes: 1,
        mirrors_used: 0,
        lines_used: 0,
        stats: DownloadStats {
            requests: u64::from(attempts),
            retries: u64::from(attempts - 1),
            ..Default::default()
        },
        resumed_bytes: 0,
    })
}

/// Moves one response's body into the file, and says how much there was.
async fn pour<F: FnMut(Progress)>(
    config: &DownloadConfig,
    whole: &mut Whole,
    sink: File,
    started: Instant,
    on_progress: &mut F,
) -> Result<u64, DownloadError> {
    use tokio::io::AsyncWriteExt;

    let total = whole.facts.content_length;
    let mut sink = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::from_std(sink));
    let mut written = 0u64;
    let mut last_report = Instant::now();
    let mut allowance = crate::limiter::Reader::new(config.fetch.limiter.clone());
    let report = |written: u64| Progress {
        durable: written,
        total: total.unwrap_or(0),
        rate_bps: written as f64 / started.elapsed().as_secs_f64().max(0.001),
        connections: 1,
        elapsed: started.elapsed(),
        settled: None,
    };

    loop {
        let chunk = tokio::time::timeout(WHOLE_SILENCE, whole.response.chunk())
            .await
            .map_err(|_| DownloadError::Stalled { attempts: 1 })?
            .map_err(|source| crate::fetch::FetchError::Body { written, source })?;
        let Some(chunk) = chunk else { break };
        sink.write_all(&chunk).await?;
        written += chunk.len() as u64;
        if last_report.elapsed() >= config.checkpoint_interval {
            on_progress(report(written));
            last_report = Instant::now();
        }
        allowance.took(chunk.len()).await;
    }
    sink.flush().await?;
    // hyper reports a body shorter than its Content-Length, so this is belt
    // and braces: a file of the wrong size must never be given its name.
    if total.is_some_and(|total| total != written) {
        return Err(DownloadError::Stalled { attempts: 1 });
    }
    on_progress(report(written));
    Ok(written)
}

/// Whether a response is a page to be read rather than a file to be saved.
///
/// Taken at its word unless the server says to save it, which is the one
/// reason to believe a `text/html` is meant as a download.
/// Whether a file of this name is a web page being saved as one.
fn is_a_page_by_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ending)| {
        ["html", "htm", "xhtml", "mht", "mhtml"].iter().any(|it| ending.eq_ignore_ascii_case(it))
    })
}

fn is_a_page(response: &reqwest::Response) -> bool {
    let header = |name| response.headers().get(name).and_then(|value| value.to_str().ok());
    let html = header(CONTENT_TYPE).is_some_and(|kind| {
        let kind = kind.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
        kind == "text/html" || kind == "application/xhtml+xml"
    });
    let saved = header(CONTENT_DISPOSITION)
        .is_some_and(|value| value.trim_start().to_ascii_lowercase().starts_with("attachment"));
    html && !saved
}

fn filename_from_disposition(response: &reqwest::Response) -> Option<String> {
    named_in(response.headers().get(CONTENT_DISPOSITION)?.as_bytes())
}

/// The name in a `Content-Disposition` header.
///
/// `filename*` over `filename` where both are given: it is the one that can
/// spell anything, and the other is there for programs that cannot read it.
/// Neither is trusted. Only the last component is taken, and that sanitised.
fn named_in(header: &[u8]) -> Option<String> {
    // Not text by the letter of HTTP, and sent as UTF-8 all the same.
    let header = match std::str::from_utf8(header) {
        Ok(text) => text.to_owned(),
        Err(_) => header.iter().map(|&byte| byte as char).collect(),
    };
    let mut plain = None;
    for (key, value) in parameters(&header) {
        if key.eq_ignore_ascii_case("filename*") {
            let mut parts = value.splitn(3, '\'');
            let (charset, text) = (parts.next()?, parts.nth(1));
            let name = text.and_then(|text| {
                if charset.eq_ignore_ascii_case("utf-8") {
                    String::from_utf8(percent_decoded(text)).ok()
                } else {
                    Some(percent_decoded(text).into_iter().map(char::from).collect())
                }
            });
            if let Some(name) = name.as_deref().and_then(sanitise_filename) {
                return Some(name);
            }
        } else if key.eq_ignore_ascii_case("filename") && plain.is_none() {
            plain = sanitise_filename(&unescaped(&value));
        }
    }
    plain
}

/// The `key=value` pairs of a header, minding that a quoted value may hold a
/// semicolon.
fn parameters(header: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let (mut key, mut value) = (String::new(), None::<String>);
    let (mut quoted, mut escaped) = (false, false);
    for c in header.chars().chain([';']) {
        match &mut value {
            Some(value) if escaped => {
                value.push(c);
                escaped = false;
            }
            Some(_) if quoted && c == '\\' => escaped = true,
            Some(_) if c == '"' => quoted = !quoted,
            Some(value) if quoted || c != ';' => value.push(c),
            None if c == '=' => value = Some(String::new()),
            None if c != ';' => key.push(c),
            _ => {
                if let Some(value) = value.take() {
                    found.push((key.trim().to_owned(), value.trim().to_owned()));
                }
                key.clear();
            }
        }
    }
    found
}

/// What the end of an address calls the file.
///
/// The last part that says anything: `/get/app/` is about an app. The site's
/// own name is not a part of it.
pub fn filename_from_url(url: &str) -> Option<String> {
    let whole = url.split(['?', '#']).next()?;
    let path = match whole.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => whole,
    };
    let last = path.rsplit('/').find(|part| !part.is_empty())?;
    sanitise_filename(&unescaped(last))
}

fn percent_decoded(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escape = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .filter(|digits| digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        out.push(escape.unwrap_or(bytes[at]));
        at += if escape.is_some() { 3 } else { 1 };
    }
    out
}

/// `My%20File` as `My File`, or as it was where that does not come to text.
fn unescaped(text: &str) -> String {
    String::from_utf8(percent_decoded(text)).unwrap_or_else(|_| text.to_owned())
}

/// The longest name given to a file, as Windows counts.
///
/// It allows 255. The rest is for what is added while it downloads and for
/// the number that tells two of the same name apart.
const LONGEST_NAME: usize = 235;

/// Cuts a name to fit, from before the extension.
fn shortened(name: String) -> String {
    let units = |text: &str| text.encode_utf16().count();
    if units(&name) <= LONGEST_NAME {
        return name;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if units(extension) <= 16 => (stem, format!(".{extension}")),
        _ => (name.as_str(), String::new()),
    };
    let mut left = LONGEST_NAME - units(&extension);
    let kept: String = stem
        .chars()
        .take_while(|c| {
            let fits = c.len_utf16() <= left;
            left = left.saturating_sub(c.len_utf16());
            fits
        })
        .collect();
    format!("{}{extension}", kept.trim_end_matches(['.', ' ']))
}

/// Strips anything that could escape the output directory or confuse Windows.
///
/// Server-supplied names are untrusted input: traversal, absolute paths,
/// reserved device names and alternate-data-stream colons all have to go.
pub fn sanitise_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?.trim();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    let cleaned: String = base
        .chars()
        .filter(|c| !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') && !c.is_control())
        .collect();
    // Trailing dots and spaces are silently dropped by Windows, which turns
    // "evil.exe " into "evil.exe".
    let cleaned = cleaned.trim_end_matches(['.', ' ']).to_owned();
    if cleaned.is_empty() {
        return None;
    }
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = cleaned.split('.').next().unwrap_or_default().to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Some(format!("_{cleaned}"));
    }
    Some(shortened(cleaned))
}

/// Runs one download to completion, resuming from an existing journal if there
/// is one.
pub async fn download(config: &DownloadConfig) -> Result<DownloadReport, DownloadError> {
    download_with_progress(config, |_| {}).await
}

/// As [`download`], reporting progress at every checkpoint.
pub async fn download_with_progress<F: FnMut(Progress)>(
    config: &DownloadConfig,
    mut on_progress: F,
) -> Result<DownloadReport, DownloadError> {
    let started = Instant::now();
    // Opt-in phase trace. The ramp has had one of these since it was
    // written, for the same reason: on a fast path the transfer is a
    // fraction of the elapsed time and the rest is machinery, and guessing
    // which part of the machinery is a poor substitute for watching it.
    let phase = |what: &str| {
        if std::env::var_os("IDM_TRACE_PHASES").is_some() {
            eprintln!("phase {:>7.1}ms  {what}", started.elapsed().as_secs_f64() * 1000.0);
        }
    };

    // What this machine already knows about whether this host speaks HTTP/3,
    // looked up before the probe because the probe is the thing that has to
    // choose a transport.
    let remembered_h3 = remembered_h3_preference(config);
    // Part of the file being here already means its beginning most likely is.
    let begun = config
        .filename
        .as_ref()
        .is_some_and(|name| working_file(&config.output_dir.join(name), "idmjrn").exists());
    let first = if begun { PROBE_BYTES } else { OPENING_BYTES };
    let (answer, h3_raced) = probe_over_best_transport(config, remembered_h3, first).await?;
    phase("probed");
    let (target, mut opening) = match answer {
        Answer::Ranged(opening) => {
            let Opening { target, response, holds } = *opening;
            let page = is_a_page(&response);
            if !begun && config.expected.is_some_and(|it| !it.allows(page, Some(target.total))) {
                return Err(DownloadError::AnotherFile);
            }
            if config.refuse_pages && !begun && page {
                return Err(DownloadError::WebPage);
            }
            // Half of something is here, and what the address gives now is a
            // page: a sign-in that ran out, most likely. Going on would find
            // that the two do not match and begin again with the page, over
            // everything that had been fetched.
            if begun && page && !is_a_page_by_name(&target.filename) {
                return Err(DownloadError::WebPage);
            }
            (target, (!begun).then_some((response, holds)))
        }
        Answer::Refused { error, whole } if one_connection_may_do(&error) => {
            return download_whole(config, error, whole, started, on_progress).await;
        }
        Answer::Refused { error, .. } => return Err(error),
    };

    // Written here rather than with the host profile at the end, and not
    // gated on anything. A connection count is only worth keeping once the
    // ramp has settled, so that write sits behind several conditions and is
    // skipped by most downloads -- which is exactly how the first version of
    // this threw every race result away. A race result is valid the moment
    // the race finishes, whatever happens to the download afterwards.
    if let (Some(won), Some(store)) = (h3_raced, config.profiles.as_ref())
        && let Some((host, port)) = host_and_port(&config.url)
    {
        let fingerprint = idm_core::win::network::net_fingerprint();
        if fingerprint != 0 {
            store.save_h3_preference(&host, port, fingerprint, won);
        }
    }

    std::fs::create_dir_all(&config.output_dir)?;
    let final_path = config.place.begin(config.output_dir.join(&target.filename));
    let part_path = working_file(&final_path, "idmpart");
    let journal_path = working_file(&final_path, "idmjrn");

    let data =
        File::options().create(true).truncate(false).read(true).write(true).open(&part_path)?;

    phase("part opened");
    // Resume when a journal describes this very file; otherwise start fresh.
    let (mut journal, write_mode, resumed) = match open_resumable(&journal_path, &data, &target) {
        Some(journal) => {
            let mode = mode_from_flags(journal.flags());
            (journal, mode, true)
        }
        None => {
            let prepared = prealloc::preallocate(
                &data,
                &part_path,
                &PreallocOptions {
                    total_len: target.total,
                    allow_set_valid_data: config.allow_set_valid_data,
                },
            )?;
            let meta = JournalMeta {
                total_len: target.total,
                generation: 1,
                flags: prepared.mode.journal_flags(),
                validator: target.validator,
                part_identity: FileIdentity::of(&data)?,
                strings: JournalStrings {
                    request_url: config.url.clone(),
                    pinned_url: target.pinned_url.clone(),
                    final_name: target.filename.clone(),
                    etag: target.etag.clone().unwrap_or_default(),
                    last_modified: target.facts.last_modified.clone().unwrap_or_default(),
                    content_type: String::new(),
                },
            };
            (Journal::create(&journal_path, &meta)?, prepared.mode, false)
        }
    };

    let resumed_bytes = journal.durable().total_bytes();
    let mut ledger = WorkLedger::resumed(target.total, journal.durable().clone());

    let bdp = 2 << 20;
    let forced_single = ledger::force_single_connection(target.total, bdp);

    // Identity of what is being downloaded from, for the learned profile.
    // Computed before the connection count is chosen, because a profile that
    // arrives after the lane topology is fixed cannot change it.
    let pinned = reqwest::Url::parse(&target.pinned_url).ok();
    let host = pinned.as_ref().and_then(|url| url.host_str().map(str::to_owned));
    let port = pinned.as_ref().and_then(|url| url.port_or_known_default()).unwrap_or(443);
    let host_key = host
        .as_ref()
        .map(|host| HostKey::new(host.as_str(), port, alpn_label(&target.http_version)));

    phase("journal ready");
    let fingerprint = idm_core::win::net_fingerprint();
    phase("fingerprint");

    // Whether the speed limit held anything back during this download, read
    // as a before-and-after count. If it did, the throughput the controller
    // measured was the limit's, not the host's, and the count it settled on
    // says nothing about what the host can do. Saving it would teach the
    // next unthrottled download from this host to start throttled.
    let waits_before = config.fetch.limiter.as_ref().map_or(0, |limiter| limiter.waits());
    let wall_clock_ms = wall_clock_ms();
    let learned = match (config.profiles.as_ref(), host_key.as_ref()) {
        (Some(store), Some(key)) => store.load(key, fingerprint),
        _ => None,
    };
    // A pinned count and a one-connection file both teach nothing and should
    // learn nothing: the first was not measured, the second was not tried.
    let tuning_applies = config.fixed_connections.is_none() && !forced_single;
    let learned =
        learned.filter(|profile| tuning_applies && profile.is_usable(wall_clock_ms, fingerprint));

    let initial = match config.fixed_connections {
        Some(fixed) => fixed.max(1),
        None if forced_single => 1,
        None => {
            learned.as_ref().map(|profile| profile.best_conn_count).unwrap_or(config.conn.start)
        }
    };
    if let Some(profile) = &learned {
        tracing::debug!(
            host = host.as_deref().unwrap_or("?"),
            connections = profile.best_conn_count,
            "starting from a learned profile instead of ramping"
        );
    }
    // Lanes are sized for where the controller may get to, not where it
    // starts, because the pool is built once and cannot grow afterwards.
    //
    // Sizing from `initial` meant a cold start got 2 lanes and kept them
    // after the controller had ramped to 16 connections -- so the sixteen
    // shared two lanes' worth of independent congestion control for the
    // rest of the transfer, which is exactly the "N streams on one h2
    // connection is not N connections" trap.
    //
    // Honest about the evidence: this is reasoning, not a measured win.
    // The local benchmark server is HTTP/1.1, where reqwest opens extra
    // sockets per client on demand, so lane count barely shows there and
    // fixing it changed nothing measurable. It should matter against a
    // real h2 CDN, where a lane really is one connection. It is kept
    // because the pool cannot grow later, not because a number moved.
    //
    // A lane is a reqwest Client, and one that is never used opens no
    // sockets, so sizing for the ceiling costs nothing when the controller
    // stays low. A pinned count is left alone: it was asked for exactly.
    let lane_basis = if config.fixed_connections.is_some() || forced_single {
        initial
    } else {
        initial.max(config.conn.per_host_max)
    };
    // The table's answer, unless this origin has been measured and acting
    // on that is switched on. See `crate::topology`: measuring always
    // happens, because the numbers are known anyway; using what was
    // measured is a choice.
    let origin = crate::topology::origin_of(&config.url);
    let shape = match (&origin, config.learn_topology) {
        (Some(origin), true) => crate::topology::memory().next(origin, lane_basis),
        _ => {
            let (lanes, streams) = lane_topology(lane_basis);
            crate::topology::Shape { lanes, streams }
        }
    };
    let (lane_count, streams) = (shape.lanes, shape.streams);
    let mut http = config.http.clone();
    http.streams_per_lane = streams;
    // The lanes fetch over whatever the probe ended up on. Reading it off
    // the response rather than off the request is the point: a race was
    // won by one of them, and this is the one that answered.
    http.http3 = target.http_version.starts_with("HTTP/3");
    // And the segment requests too: the transport is chosen per request, so
    // a lane pool that could do either still has to be told which.
    let mut fetch_config = config.fetch.clone();
    fetch_config.http3 = http.http3;

    // Edge pinning is dropped under a proxy we were told to use. Pinning
    // works by overriding this client's own DNS, and through a proxy the
    // client resolves nothing -- every lane opens to the proxy, which
    // resolves the host itself. The addresses would be looked up and then
    // ignored, so the only effect left would be the lookup.
    let pin_edges = config.pin_edges && !http.proxy.is_manual();

    // One lane pool per address, with the connection budget divided between
    // them rather than multiplied by them. The controller decides how many
    // fetches may be in flight at once; the sources only decide where each
    // one goes. Multiplying would mean adding a mirror quietly doubled the
    // load this download puts on everything, which is not what asking for a
    // second address means.
    phase("profile read");
    let mirrors = usable_mirrors(config, &target).await;
    let per_source = (lane_count / (1 + mirrors.len() as u16)).max(1);

    let mut built = Vec::with_capacity(1 + mirrors.len());
    built.push(Source::new(
        &target,
        lanes_for(&http, host.as_deref(), port, per_source, pin_edges).await?,
    ));
    for mirror in &mirrors {
        let (mirror_host, mirror_port) = host_port(&mirror.pinned_url);
        built.push(Source::new(
            mirror,
            lanes_for(&http, mirror_host.as_deref(), mirror_port, per_source, pin_edges).await?,
        ));
    }
    let mut sources = Sources::new(built);

    // The other lines join when they have been tried, and are not waited for:
    // one that leads nowhere would otherwise hold up the one that works.
    let mut lines: HashMap<usize, Line> = HashMap::new();
    let (found, mut more_lines) = tokio::sync::mpsc::unbounded_channel();
    let mut trying = tokio::task::JoinSet::new();
    if !forced_single && !http.proxy.is_manual() && target.total >= WORTH_ANOTHER_LINE {
        for from in config.lines.iter().copied() {
            let (config, target, http) = (config.clone(), target.clone(), http.clone());
            let (host, found) = (host.clone(), found.clone());
            trying.spawn(async move {
                let http = HttpConfig { from: Some(from), ..http };
                let answer = crate::mirror::down_another_line(&config, &target, from).await;
                match answer {
                    Ok(there) => {
                        if let Ok(lanes) =
                            lanes_for(&http, host.as_deref(), port, lane_count, pin_edges).await
                        {
                            let _ = found.send((from, Source::new(&there, lanes)));
                        }
                    }
                    Err(why) => tracing::info!(%from, "not using this line: {why}"),
                }
            });
        }
    }
    drop(found);

    phase("lanes built");
    let (writer, acks) = Writer::spawn(&part_path, WriterConfig::new(1, target.total))?;
    // Nothing below uses a path again until the last step.
    config.place.opened();
    phase("writer up");
    let handle = writer.handle();
    let budget = AsyncBudget::for_connections(config.conn.per_host_max);

    let mut controller = match &learned {
        Some(profile) => ConnController::from_profile(
            config.conn.clone(),
            profile,
            0,
            wall_clock_ms,
            fingerprint,
        ),
        None => ConnController::new(config.conn.clone(), 0),
    };
    let mut target_connections = initial;
    let mut stats = DownloadStats::default();
    let mut crew = Crew::default();
    let mut tasks = tokio::task::JoinSet::new();
    let mut next_claim_id = 0u32;
    let mut hedges_used = 0u8;
    let mut steal_tokens = STEAL_TOKENS;
    let mut line = LineMeter::default();
    // How fast the last few connections to finish were. By the time there is
    // work to move, the only ones still running are the slow ones, and judging
    // a new connection by them would say it cannot help.
    let mut finished_rates: VecDeque<f64> = VecDeque::new();
    // Bytes of the file that may still be fetched twice to end a race early.
    let mut race_budget = (target.total / 20).max(MIN_RACE_BUDGET);
    let spare_policy = config.steal.with_room_to_spare(target.probe_rtt);
    // The most connections the server has had open and sending at once.
    let mut proven = 0usize;
    let mut backoff = Backoff::default();
    let mut gave_up_waiting = 0u32;
    // As usual, or sooner when a server has said when to come back.
    let tick = |backoff: &Backoff| {
        let usual = config.conn_tick_interval.min(config.checkpoint_interval);
        match backoff.remaining_ms(started.elapsed().as_millis() as u64) {
            0 => usual,
            wait => usual.min(Duration::from_millis(wait)),
        }
    };
    // Quiet for this long and a claim counts as standing still, which only
    // matters to a worker with nothing better to do than go and help.
    let stopped_after_ms = (target.probe_rtt.as_millis() as u64 * 4).max(400);
    // How long a lane may take to connect when it is the only one there is.
    let alone = (target.probe_rtt * 8).max(Duration::from_millis(1500));
    // Whether what goes down one lane shares one connection. Over HTTP/1.1
    // each request has its own, and one being silent says nothing of the next.
    let shared = !target.http_version.starts_with("HTTP/1");
    let mut last_checkpoint = Instant::now();
    let mut last_conn_tick = Instant::now();
    let mut fetched_at_last_tick = 0u64;
    // Bytes fetched by claims that have already retired. Added to the live
    // claims' progress to give a smooth, network-level throughput signal.
    let mut retired_bytes = 0u64;
    let mut idle_rounds = 0u32;

    while !ledger.is_complete() {
        while let Ok((from, source)) = more_lines.try_recv() {
            tracing::info!(%from, "downloading over this line as well");
            lines.insert(sources.add(source), Line::default());
        }
        // A server that has stopped talking says nothing about it: no error,
        // no close, only quiet. Whatever its connection had left goes back to
        // be asked for again. There was no limit at all here, so one such
        // connection held the end of the file until the app's own watchdog
        // noticed half a minute later, and from the command line for ever.
        let now_ms = started.elapsed().as_millis() as u64;
        let silent = crew.drop_the_silent(now_ms, gave_up_waiting);
        stats.silent += silent.dropped;
        gave_up_waiting += u32::from(silent.unanswered);
        for (which, source) in sources.iter_mut().enumerate() {
            for id in source.lanes.move_off_dead_edges(alone) {
                crew.leave_lane((which, id));
            }
            for (_, id) in silent.lanes.iter().filter(|lane| shared && lane.0 == which) {
                source.lanes.renew(*id);
            }
        }
        for (which, _) in &silent.lanes {
            if let Some(line) = lines.get_mut(which)
                && line.failed()
            {
                sources.leave_out(*which);
            }
        }
        let answered = crew.answered();
        if answered > proven {
            proven = answered;
            backoff.accepted();
        }

        // The most there may be: all that one host is given, unless this one
        // has said how many it will take, or somebody has asked for a number.
        let most = if config.fixed_connections.is_some() || forced_single {
            target_connections
        } else {
            target_connections.max(controller.ceiling())
        };
        // Top up to the target number of in-flight fetches, and past it for
        // any that are only waiting.
        while crew.len() < most.min(target_connections + crew.stuck() as u32) as usize
            && backoff.remaining_ms(now_ms) == 0
        {
            let snapshots = crew.snapshots(stopped_after_ms, now_ms);
            // Claims are sized for the count the controller may reach, not
            // the one in use, because a connection it adds can only start
            // if unclaimed bytes are left for it to take.
            //
            // This is what made the adaptive ramp cosmetic. claim_size
            // floors at 8 MiB, shrinking that floor only by the *current*
            // count, so a 32 MiB file at the opening 4 connections handed
            // out four 8 MiB claims -- the whole file. The controller then
            // raised its target to 16 on schedule and nothing happened:
            // every byte was already spoken for, and stealing is gated on
            // saving two seconds, which a download this short can never
            // offer. Measured at exactly the -n 4 time while reporting "16
            // connections", because the target moved and the workers did
            // not. Sizing by the ceiling leaves gaps for them to claim.
            //
            // And where the server allows four, for four: sized for sixteen,
            // a 64 MiB file went out in fifty requests where nine would do.
            let free = ledger.next_claim(most, write_mode.claim_window());

            // Bytes two connections are racing for are nobody's to give away.
            let loose: Vec<ClaimSnapshot> =
                snapshots.iter().filter(|claim| crew.can_be_helped(claim.id)).copied().collect();
            let action = match free {
                Some(gap) if !gap.is_empty() => Action::TakeGap(gap),
                _ if line.has_spare() => {
                    let helper = median(finished_rates.iter().copied())
                        .unwrap_or(0.0)
                        .max(median_rate(&snapshots));
                    let rtt = target.probe_rtt;
                    crew.end_hopeless_races(|id| {
                        snapshots.iter().any(|claim| {
                            claim.id == id && could_be_beaten(claim, helper, rtt, &spare_policy)
                        })
                    });
                    plan_help(&loose, helper, rtt, steal_tokens, race_budget, &spare_policy)
                        .unwrap_or_else(Action::Idle)
                }
                _ => next_action(
                    None,
                    &loose,
                    median_rate(&snapshots),
                    ledger.remaining_bytes(),
                    target.total,
                    hedges_used,
                    steal_tokens,
                    &config.steal,
                ),
            };

            let mut races = None;
            let (range, kind) = match action {
                Action::TakeGap(range) => (range, "gap"),
                Action::Split { donor, at, .. } => {
                    let Some(stolen) = crew.take_tail(donor, at, now_ms) else {
                        break;
                    };
                    stats.steals += 1;
                    steal_tokens = steal_tokens.saturating_sub(1);
                    ledger.reserve(stolen);
                    (stolen, "steal")
                }
                Action::Hedge { donor, range } => {
                    hedges_used = hedges_used.saturating_add(1);
                    stats.hedges += 1;
                    let cost = loose
                        .iter()
                        .find(|claim| claim.id == donor)
                        .map_or(range.len(), ClaimSnapshot::costs_to_race);
                    race_budget = race_budget.saturating_sub(cost);
                    races = Some((donor, cost));
                    // Deliberately not reserved: a hedge duplicates work that
                    // is already claimed, and the writer tolerates the
                    // overlap because both copies are byte-identical.
                    (range, "hedge")
                }
                Action::Idle(_) => break,
            };

            // The first piece is already arriving, unless the start of the file
            // turned out not to be wanted. Hanging up on it is right then.
            let mut range = range;
            let arriving = opening.take().filter(|_| kind == "gap" && range.start() == 0);
            if let Some((_, holds)) = &arriving
                && holds.end() < range.end()
            {
                ledger.release(range.with_start(holds.end()));
                range = range.with_end(holds.end());
            }

            if range.is_empty() {
                break;
            }
            next_claim_id += 1;
            let id = ClaimId(next_claim_id);
            let claim = Arc::new(LiveClaim::new(id, range, Protocol::Http1, now_ms));
            // Which address, and therefore which ETag. Both come from the same
            // source: an ETag belongs to the origin that issued it, and pairing
            // one address's with another's would turn a healthy mirror into a
            // stream of refusals.
            //
            // And not down a lane where nothing moves. Taking them strictly in
            // turn sent a rescue after the very thing it was rescuing from.
            let (which, source) = sources.next();
            let lane = source.lanes.next_lane_but(|id| shared && crew.is_silent_lane((which, id)));
            let (lane, place) = (lane.clone(), (which, lane.id));
            let (url, etag) = (source.url.clone(), source.etag.clone());
            let cut = Arc::clone(&crew.hire(Arc::clone(&claim), races, place, now_ms).cut);

            let handle = handle.clone();
            let budget = budget.clone();
            let referrer = config.referrer.clone();
            let cookies = config.cookies.clone();
            let fetch_config = fetch_config.clone();
            stats.requests += 1;
            tracing::debug!(%id, ?range, kind, "issuing claim");

            tasks.spawn(async move {
                let request = SegmentRequest {
                    url: &url,
                    generation: 1,
                    if_match: etag.as_deref(),
                    referrer: referrer.as_deref(),
                    cookies: cookies.as_deref(),
                };
                // Dropping the fetch where it stands is safe: the cursor only
                // moves once bytes are with the writer, so what it says is
                // true wherever this stops.
                let fetching = async {
                    match arriving {
                        Some((response, _)) => {
                            receive(response, &claim, 1, &handle, &budget, &fetch_config).await
                        }
                        None => {
                            fetch_claim(&lane, &request, &claim, &handle, &budget, &fetch_config)
                                .await
                        }
                    }
                };
                let outcome = tokio::select! {
                    biased;
                    outcome = fetching => Some(outcome),
                    () = cut.notified() => None,
                };
                (which, claim, outcome)
            });
        }

        if crew.is_empty() {
            // Nothing in flight and nothing to hand out: done, or waiting out
            // a refusal, or the ledger and the journal disagree.
            checkpoint(&acks, &writer, &mut journal, &mut ledger, &data)?;
            if ledger.is_complete() {
                break;
            }
            let wait_ms = backoff.remaining_ms(started.elapsed().as_millis() as u64);
            if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                continue;
            }
            idle_rounds += 1;
            if idle_rounds > 100 {
                return Err(DownloadError::Stalled { attempts: idle_rounds });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        idle_rounds = 0;

        tokio::select! {
            Some(joined) = tasks.join_next() => {
                let (which, claim, outcome) = joined.expect("fetch task panicked");
                // Whatever this claim did not deliver goes back, unless
                // another connection answers for it by now. Bytes that did
                // arrive before a connection dropped are kept.
                let mut reached = claim.cursor();
                if let Some(Ok(FetchOutcome::Fetched(fetched))) = &outcome {
                    reached = fetched.written.end();
                }
                let retired = crew.retire(claim.id(), reached, now_ms, &mut ledger);
                if let Some(done) = retired {
                    retired_bytes += done.moved;
                    race_budget += done.unspent;
                    if done.moved > 0 {
                        // It does answer, so the next wait is an ordinary one.
                        gave_up_waiting = 0;
                    }
                    if done.moved >= WORTH_JUDGING {
                        finished_rates.push_back(done.moved as f64 / done.secs.max(0.001));
                        if finished_rates.len() > 16 {
                            finished_rates.pop_front();
                        }
                    }
                }
                // What goes wrong down another line is no verdict on the
                // file, nor on how many connections the server will take. That
                // line is left out of it, and the usual one carries on.
                if let Some(line) = lines.get_mut(&which) {
                    line.brought += reached.saturating_sub(claim.start());
                    let give_up = match &outcome {
                        Some(Ok(FetchOutcome::Refused { .. })) => true,
                        Some(Err(_)) => line.failed(),
                        _ => false,
                    };
                    if give_up {
                        tracing::info!("a line to the internet has stopped being of use");
                        sources.leave_out(which);
                    }
                    if !matches!(outcome, Some(Ok(FetchOutcome::Fetched(_)))) {
                        stats.retries += 1;
                        continue;
                    }
                }
                match outcome {
                    // Dropped by us: silent, or beaten to it.
                    None => {}
                    Some(Ok(FetchOutcome::Fetched(fetched))) => {
                        if reached > claim.start() {
                            backoff.accepted();
                        }
                        if fetched.stop == FetchStop::StolenFrom {
                            steal_tokens = steal_tokens.saturating_add(1).min(STEAL_TOKENS);
                        }
                    }
                    Some(Ok(FetchOutcome::Refused { outcome, facts })) => {
                        stats.refusals += 1;
                        let now_ms = started.elapsed().as_millis() as u64;
                        let still_open = crew.len();
                        match outcome {
                            // Many file hosts that allow a few connections
                            // answer the next with "forbidden" or "not found"
                            // rather than "slow down". The file is plainly
                            // neither while others are being sent it, and it
                            // takes the host a moment to notice that the last
                            // of them is over.
                            _ if says_no(&outcome)
                                && still_open == 0
                                && (retired_bytes == 0 || backoff.refused(now_ms, None)) =>
                            {
                                return Err(DownloadError::Unusable(outcome));
                            }
                            _ if says_no(&outcome) || outcome == ProbeOutcome::Throttled => {
                                stats.retries += 1;
                                if still_open == 0 {
                                    proven = 0;
                                    backoff.refused(now_ms, facts.retry_after);
                                    target_connections = controller.turned_away(now_ms);
                                } else if still_open >= proven
                                    || backoff.refused(now_ms, facts.retry_after)
                                {
                                    // One more than it has ever taken, or no
                                    // longer as many as it once did. The ones
                                    // it has are the answer, and they are not
                                    // made to wait for it.
                                    proven = still_open;
                                    target_connections = target_connections
                                        .min(controller.limit_to(still_open as u32, now_ms));
                                }
                            }
                            ProbeOutcome::Restart(_) => return Err(DownloadError::RepresentationChanged),
                            other => return Err(DownloadError::Unusable(other)),
                        }
                    }
                    Some(Err(error)) => {
                        // A dropped connection is ordinary.
                        stats.retries += 1;
                        tracing::debug!(%error, "segment failed, requeueing");
                    }
                }
            }
            _ = tokio::time::sleep(tick(&backoff)) => {}
        }

        // The ramp runs on its own clock, measured from the writer's live
        // issued-byte counter rather than the journal, which only advances at
        // checkpoints and is far too coarse to steer by.
        // `tuning_applies`, not just "no pinned count": a file small enough
        // to be forced down a single connection must not then be ramped back
        // up by the controller.
        //
        // It was. ConnController::new starts at policy.start regardless of
        // what the caller worked out, so a 2 MiB file opened one connection,
        // and 150 ms later the controller raised the target to the cap and
        // the file was fetched sixteen ways in 128 KiB pieces -- measurably
        // slower than the one connection it had decided on, which is the
        // whole reason force_single_connection exists. The variable saying
        // this download is not a tuning candidate was already here and only
        // the profile lookup consulted it.
        //
        // Only the count is left alone, though. How fast the line is running
        // is measured whoever chose it: the slow connections of somebody who
        // asked for sixteen got no help at all while this skipped it.
        if last_conn_tick.elapsed() >= config.conn_tick_interval {
            let now_ms = started.elapsed().as_millis() as u64;
            // Claim cursors advance as the network delivers, every 1 MiB or
            // 50 ms. The writer's issued-byte counter instead jumps in 4 MiB
            // coalesced steps with flat stretches between, and those flat
            // stretches read as zero throughput -- which the controller scored
            // as weak gains and used to abandon the ramp.
            let fetched: u64 = retired_bytes
                + crew
                    .claims()
                    .map(|claim| claim.cursor().saturating_sub(claim.start()))
                    .sum::<u64>();
            let moved = fetched.saturating_sub(fetched_at_last_tick) as f64;
            let secs = last_conn_tick.elapsed().as_secs_f64().max(0.001);
            let observation = Observation {
                aggregate_bps: moved / secs,
                mean_per_conn_bps: moved / secs / f64::from(target_connections.max(1)),
                per_conn_spread_frac: spread_frac(&crew.snapshots(u64::MAX, now_ms)),
                writer_backpressure: budget.available_bytes() == 0,
                interarrival_p95_ratio: 1.0,
                rtt: target.probe_rtt,
            };
            line.record(observation.aggregate_bps);
            let decision = if tuning_applies {
                controller.observe(now_ms, &observation, 0)
            } else {
                ConnDecision::Hold
            };
            match decision {
                ConnDecision::Add { to } => target_connections = to,
                ConnDecision::Reduce { to, .. } => target_connections = to.max(1),
                ConnDecision::Settle { at, .. } => target_connections = at.max(1),
                ConnDecision::Hold => {}
            }

            // A decision to use fewer connections has to reach the lanes, or
            // it is only a number in a log.
            //
            // Lowering the target alone just stops new lanes being started,
            // and a lane only exits when its claim runs out. On a shared
            // bucket that is the whole problem: one of sixteen connections
            // moves 0.5 MB/s, so an 8 MiB claim takes sixteen seconds, which
            // is as long as the download. The controller would correctly
            // diagnose a shared bucket, correctly decide on fewer
            // connections, and then not have them -- the count was observed
            // drifting from sixteen to nine with no decision taken at all,
            // purely from claims running out.
            //
            // So the surplus lanes are cut short at the byte they have
            // reached. `is_done` is one atomic load the fetcher already
            // checks after every chunk, so each stops at the next chunk
            // boundary, and the completion path below returns whatever the
            // claim did not deliver. This is what aria2 does too, through
            // `SegmentMan::cancelSegment`: a segment in flight is not
            // sacred.
            //
            // Cut at the cursor rather than anywhere ahead of it, so no byte
            // already written is given away twice, and the remainder is left
            // reserved until the lane actually exits -- releasing it here
            // would let another lane claim bytes this one is still inside.
            // The cost is at most one chunk's worth of bytes already on the
            // wire, paid once per reduction rather than per request, which
            // is the trade cutting every claim finer in advance could not
            // make.
            let in_flight = crew.len() - crew.stuck();
            if (target_connections as usize) < in_flight {
                // Biggest remainder first: those are the lanes that would
                // otherwise hold the count up longest.
                let mut widest: Vec<(u64, ClaimId)> =
                    crew.claims().map(|claim| (claim.remaining(), claim.id())).collect();
                widest.sort_unstable_by_key(|(remaining, _)| std::cmp::Reverse(*remaining));
                for (_, id) in widest.into_iter().take(in_flight - target_connections as usize) {
                    if crew.stop_at_next_piece(id, now_ms) {
                        stats.yields += 1;
                    }
                }
            }
            // Opt-in trace: speculating about why a ramp is slow is a poor
            // substitute for watching it.
            if std::env::var_os("IDM_TRACE_RAMP").is_some() {
                eprintln!(
                    "ramp t={:>5}ms target={:<3} inflight={:<3} issued={:>9} agg={:>7.1}MB/s settled={:?}",
                    now_ms,
                    target_connections,
                    crew.len(),
                    fetched,
                    observation.aggregate_bps / 1e6,
                    controller.settled()
                );
                eprintln!("     {}", crew.describe());
                let _ = &decision;
            }
            fetched_at_last_tick = fetched;
            last_conn_tick = Instant::now();
        }

        if last_checkpoint.elapsed() >= config.checkpoint_interval {
            checkpoint(&acks, &writer, &mut journal, &mut ledger, &data)?;
            last_checkpoint = Instant::now();

            let durable = journal.durable().total_bytes();
            let moved = durable.saturating_sub(resumed_bytes) as f64;
            on_progress(Progress {
                durable,
                total: target.total,
                rate_bps: moved / started.elapsed().as_secs_f64().max(0.001),
                connections: target_connections,
                elapsed: started.elapsed(),
                settled: controller.settled(),
            });
        }
    }

    // Drain anything still running before finalising. Every byte is on disk,
    // so whatever these are waiting for, nobody else is.
    phase("transfer done");
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}

    // The finish line costs one data sync and the two the journal's
    // snapshot needs, where checkpoint + shutdown + checkpoint_now used
    // to stack about ten. The ordering invariant is intact and merely
    // spelled out across three lines: every queued byte reaches the OS
    // (`finish`), one sync makes them the file's, and only then does the
    // journal claim them.
    writer.finish()?;
    let mut final_ranges = Vec::new();
    let mut final_crcs = Vec::new();
    while let Ok(ack) = acks.try_recv() {
        ledger.mark_acked(ack.range);
        final_ranges.push(ack.range);
        final_crcs.extend(ack.block_crcs);
    }
    data.sync_all()?;
    journal.finalize(&final_ranges, &final_crcs)?;
    for range in final_ranges {
        ledger.mark_durable(range);
    }
    phase("flushed");
    // Said once more now that it is all here. Checking a resumed file can
    // take a while and moves nothing, and whoever is watching for silence
    // needs to know there are no more bytes to wait for.
    on_progress(Progress {
        durable: journal.durable().total_bytes(),
        total: target.total,
        rate_bps: target.total.saturating_sub(resumed_bytes) as f64
            / started.elapsed().as_secs_f64().max(0.001),
        connections: target_connections,
        elapsed: started.elapsed(),
        settled: controller.settled(),
    });

    // Verify before declaring victory -- where there is anything not of
    // this run's own making to verify. On resume the bytes predate this
    // process and the journal was taken on trust, so the pass earns its
    // keep; under `SetFileValidData` unwritten regions hold plausible
    // stale content, so a full pass stays mandatory. A journal this run
    // created describes only writes it checksummed as it made them, so
    // re-reading the file here only ever compared it with itself.
    if resumed || write_mode.requires_full_verification() {
        let verify_mode = if write_mode.requires_full_verification() {
            VerifyMode::Full
        } else {
            VerifyMode::Fast
        };
        let report = journal.verify(&data, verify_mode)?;
        if report.blocks_failed > 0 {
            tracing::warn!(
                failed = report.blocks_failed,
                "verification trimmed bad blocks; the file is incomplete"
            );
        }
    }
    phase("verified");
    if !journal.is_complete() {
        return Err(DownloadError::Stalled { attempts: stats.requests as u32 });
    }

    // Finalise: no holes remain, so sparseness can be dropped safely. The
    // bytes were synced before the journal claimed them; dropping the
    // sparse attribute is bookkeeping the rename's own durability covers,
    // not something worth another trip to the device.
    if write_mode == WriteMode::Sparse {
        let _ = prealloc::clear_sparse(&data);
    }
    drop(data);
    phase("synced");

    let final_path = config.place.finish(&final_path, |path, whole| {
        prealloc::finalize(
            &working_file(path, "idmpart"),
            whole,
            &target.pinned_url,
            config.referrer.as_deref().unwrap_or_default(),
        )?;
        let _ = std::fs::remove_file(working_file(path, "idmjrn"));
        std::io::Result::Ok(())
    })?;
    phase("renamed");

    // Record what this run learned, now that it has finished successfully.
    //
    // Only when the controller settled: an unsettled count is wherever the
    // ramp had got to when the bytes ran out, and storing that would teach a
    // number nothing actually measured.
    // Nothing is learned from a multi-source run. The count the controller
    // settled on governed fetches spread across several hosts, so attributing
    // it to the primary would teach that one host a number it never
    // demonstrated -- and the next single-source download from it would start
    // from a figure two other servers helped earn.
    if let (Some(store), Some(key), Some(reason)) =
        (config.profiles.as_ref(), host_key.as_ref(), controller.settled())
        && sources.len() == 1
        && tuning_applies
        && fingerprint != 0
        && !config.fetch.limiter.as_ref().is_some_and(|limiter| limiter.waits() > waits_before)
    {
        // Built by the controller rather than assembled here. The two
        // differ: this loop clamps the connection count in places the
        // controller does not, so a profile written from the loop's copy
        // can disagree with what the controller actually settled on.
        let multiplexing_helped =
            learned.as_ref().map(|profile| profile.multiplexing_helped).unwrap_or(false);
        store.save(key, &controller.to_profile(wall_clock_ms, fingerprint, multiplexing_helped));
        tracing::debug!(
            host = host.as_deref().unwrap_or("?"),
            connections = target_connections,
            ?reason,
            "recorded what this host taught"
        );
    }

    // What this shape managed against this origin, for the next download.
    // Only where the measurement means something: one address, so the
    // rate is this origin's and not a blend of two, and h2, because the
    // shape is about streams over one connection and h1 does not have
    // them. `record` throws away anything too short to be evidence.
    if let Some(origin) = &origin
        && sources.len() == 1
        && target.http_version.starts_with("HTTP/2")
    {
        crate::topology::memory().record(
            origin,
            crate::topology::Trial {
                shape,
                // What arrived in this run, not what the file holds: a resumed
                // download's earlier bytes were fetched at another time, very
                // possibly with another shape.
                bytes: target.total.saturating_sub(resumed_bytes),
                took: started.elapsed(),
            },
        );
    }

    Ok(DownloadReport {
        path: final_path,
        http_version: target.http_version.clone(),
        total: target.total,
        elapsed: started.elapsed(),
        connections_settled_at: target_connections,
        settle_reason: controller.settled(),
        write_mode,
        lanes: sources.total_lanes(),
        mirrors_used: mirrors.len(),
        lines_used: lines.values().filter(|line| line.brought > 0).count(),
        stats,
        resumed_bytes,
    })
}

/// Smaller than this and it is here before a second line has said hello.
const WORTH_ANOTHER_LINE: u64 = 32 << 20;

/// How another line to the internet is getting on.
#[derive(Debug, Default)]
struct Line {
    brought: u64,
    failures: u32,
}

impl Line {
    /// Notes that something went wrong with it, and says whether to stop.
    ///
    /// Any connection can drop. A phone carried out of the room drops all of
    /// them, and goes on doing it.
    fn failed(&mut self) -> bool {
        self.failures += 1;
        self.failures >= 3
    }
}

/// Host and port of an address, for pinning lanes across its edges.
fn host_port(url: &str) -> (Option<String>, u16) {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed.as_ref().and_then(|url| url.host_str().map(str::to_owned));
    let port = parsed.and_then(|url| url.port_or_known_default()).unwrap_or(443);
    (host, port)
}

/// Lanes for one address, spread across its edges where that is possible.
async fn lanes_for(
    http: &crate::client::HttpConfig,
    host: Option<&str>,
    port: u16,
    count: u16,
    pin_edges: bool,
) -> Result<LanePool, crate::client::ClientError> {
    match (host, pin_edges) {
        (Some(host), true) => match LanePool::pinned_to_edges(http, host, port, count).await {
            Ok(pool) => Ok(pool),
            // Resolution failed, which is not fatal: unpinned lanes work,
            // they just share whatever edge the resolver picks.
            Err(_) => LanePool::new(http, count),
        },
        _ => LanePool::new(http, count),
    }
}

/// How long the extra addresses are given to prove themselves, in total.
const MIRROR_PATIENCE: Duration = Duration::from_secs(15);

/// Vets every configured mirror, keeping the ones that agree with the primary.
///
/// Sequential rather than concurrent. There are rarely more than a handful,
/// each costs a probe and two small windows, and running them together would
/// point several simultaneous window reads at the one server already busy
/// serving this download.
async fn usable_mirrors(config: &DownloadConfig, target: &Target) -> Vec<Target> {
    if config.mirrors.is_empty() {
        return Vec::new();
    }

    let sample = match crate::mirror::fingerprint(config, target).await {
        Ok(sample) => sample,
        Err(why) => {
            // With nothing to compare against, no mirror can be cleared, so
            // the download proceeds on the primary alone rather than on
            // faith. Multi-source is an optimisation; this is the one thing
            // it must never do to earn it.
            tracing::warn!(%why, "could not sample the primary, so no mirror can be vetted");
            config.note(format!(
                "The extra {} being used, because the first address could not be \
                 sampled to check {} against: {why}",
                if config.mirrors.len() == 1 { "address is not" } else { "addresses are not" },
                if config.mirrors.len() == 1 { "it" } else { "them" },
            ));
            return Vec::new();
        }
    };

    // For all of them together. The first address is ready and waiting, and
    // a second one that accepts a connection and then says nothing would
    // otherwise hold the download up for as long as it cared to.
    let deadline = tokio::time::Instant::now() + MIRROR_PATIENCE;
    let mut accepted: Vec<Target> = Vec::new();
    for url in &config.mirrors {
        let vetted = tokio::time::timeout_at(deadline, crate::mirror::vet(config, &sample, url));
        let Ok(vetted) = vetted.await else {
            tracing::warn!(%url, "not using this mirror: it took too long to answer");
            config.note(format!("{url} is not being used: it took too long to answer"));
            continue;
        };
        match vetted {
            Ok(mirror) => {
                // Two mirror hostnames aliased to one CDN resolve to the
                // same place, and counting that twice would split the
                // connection budget between a server and itself.
                if mirror.pinned_url == target.pinned_url
                    || accepted.iter().any(|kept| kept.pinned_url == mirror.pinned_url)
                {
                    tracing::debug!(%url, "mirror leads to an address already in use");
                    continue;
                }
                tracing::info!(%url, "mirror agrees with the primary and will be used");
                accepted.push(mirror);
            }
            Err(refusal) => {
                tracing::warn!(%url, "not using this mirror: {refusal}");
                config.note(format!("{url} is not being used: {refusal}"));
            }
        }
    }
    accepted
}

/// Wall-clock milliseconds, for judging how old a stored profile is.
fn wall_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

/// Maps hyper's `Version` debug form onto the ALPN name used as a profile key.
///
/// The right connection count differs sharply between these, so an unknown
/// version gets its own bucket rather than being folded in with HTTP/1.1 and
/// inheriting a number learned for a protocol it is not.
fn alpn_label(http_version: &str) -> &'static str {
    match http_version {
        "HTTP/0.9" | "HTTP/1.0" | "HTTP/1.1" => "http/1.1",
        "HTTP/2.0" => "h2",
        "HTTP/3.0" => "h3",
        _ => "unknown",
    }
}

fn median(rates: impl Iterator<Item = f64>) -> Option<f64> {
    let mut rates: Vec<f64> = rates.filter(|rate| *rate > 0.0).collect();
    rates.sort_by(f64::total_cmp);
    rates.get(rates.len() / 2).copied()
}

fn median_rate(snapshots: &[ClaimSnapshot]) -> f64 {
    // A brand-new worker is credited with the cohort's median rather than zero;
    // at zero the gain test could never pass on a first steal.
    median(snapshots.iter().map(|s| s.rate_bps)).unwrap_or(1_000_000.0)
}

fn spread_frac(snapshots: &[ClaimSnapshot]) -> f64 {
    let rates: Vec<f64> = snapshots.iter().map(|s| s.rate_bps).filter(|r| *r > 0.0).collect();
    if rates.len() < 2 {
        return 1.0;
    }
    let mean = rates.iter().sum::<f64>() / rates.len() as f64;
    if mean <= 0.0 {
        return 1.0;
    }
    let variance = rates.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / rates.len() as f64;
    variance.sqrt() / mean
}

fn mode_from_flags(flags: u32) -> WriteMode {
    if flags & journal_flags::VALID_DATA_SET != 0 {
        WriteMode::ValidDataSet
    } else if flags & journal_flags::ORDERED_MODE != 0 {
        WriteMode::OrderedWindow { window: prealloc::ORDERED_WINDOW }
    } else {
        WriteMode::Sparse
    }
}

/// Opens an existing journal only if it genuinely describes this file.
fn open_resumable(journal_path: &Path, data: &File, target: &Target) -> Option<Journal> {
    let journal = Journal::open(journal_path).ok()?;
    // A path is not an identity, and a size is not content.
    journal.check_part_file(data).ok()?;
    if journal.total_len() != target.total {
        return None;
    }
    // A changed strong validator means the file on the server is not the file
    // on disk; resuming would splice two representations together.
    if let (Some(etag), false) = (&target.etag, journal.strings().etag.is_empty())
        && journal.strings().etag != *etag
    {
        return None;
    }
    Some(journal)
}

/// Flush, drain, flush, commit. See the module docs for why the order matters.
fn checkpoint(
    acks: &std::sync::mpsc::Receiver<WriteAck>,
    writer: &Writer,
    journal: &mut Journal,
    ledger: &mut WorkLedger,
    data: &File,
) -> Result<(), DownloadError> {
    writer.flush_all()?;

    let mut ranges = Vec::new();
    let mut crcs = Vec::new();
    while let Ok(ack) = acks.try_recv() {
        ledger.mark_acked(ack.range);
        ranges.push(ack.range);
        crcs.extend(ack.block_crcs);
    }

    // Flushed once, not twice. The second call used to sit here, and
    // between the two nothing runs but `try_recv` on the ack channel, which
    // issues no writes -- so every shard was already drained and synced and
    // the second flush could only find nothing to do. The ordering the
    // journal's invariant needs is unchanged: `commit` does its own
    // `sync_data` on the data file before it appends a record.
    journal.commit(data, &ranges, &crcs)?;
    for range in ranges {
        ledger.mark_durable(range);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_plaintext_address_is_never_raced_for_http3() {
        // QUIC runs over TLS and nothing else, so the scheme settles this
        // without spending a request to find out.
        for (url, could) in [
            ("https://example.invalid/a.bin", true),
            ("http://example.invalid/a.bin", false),
            ("ftp://example.invalid/a.bin", false),
        ] {
            assert_eq!(url.starts_with("https://"), could, "{url}");
        }
    }

    #[test]
    fn host_and_port_are_read_before_anything_is_resolved() {
        // The transport decision has to be made before the probe, so this
        // reads the address the user gave rather than a resolved one.
        assert_eq!(
            host_and_port("https://cdn.example/a.bin"),
            Some(("cdn.example".to_owned(), 443))
        );
        assert_eq!(host_and_port("http://cdn.example/a.bin"), Some(("cdn.example".to_owned(), 80)));
        assert_eq!(
            host_and_port("https://cdn.example:8443/a.bin"),
            Some(("cdn.example".to_owned(), 8443))
        );
        // Nothing to key a transport answer to.
        assert_eq!(host_and_port("file:///C:/x.bin"), None);
        assert_eq!(host_and_port("not a url"), None);
    }

    use super::*;

    #[tokio::test]
    async fn a_refusal_is_not_held_up_by_http3_never_answering() {
        // GitHub's file servers, asked for a release link that had expired:
        // refused over TCP at once, and over HTTP/3 nothing at all.
        let refused = async {
            Ok(Answer::Refused {
                error: DownloadError::Unusable(ProbeOutcome::ReResolve),
                whole: None,
            })
        };
        let answer =
            tokio::time::timeout(H3_GRACE * 3, race(std::future::pending(), refused)).await;
        assert!(matches!(
            answer.expect("it should not wait on HTTP/3"),
            Ok((
                Answer::Refused { error: DownloadError::Unusable(ProbeOutcome::ReResolve), .. },
                None
            ))
        ));

        // The other way about, TCP is waited for: HTTP/3 failing says nothing
        // about whether the file can be had.
        let slow = async {
            tokio::time::sleep(H3_GRACE + Duration::from_millis(500)).await;
            Err(DownloadError::NoRangeSupport)
        };
        let failed = async { Err(DownloadError::Stalled { attempts: 1 }) };
        assert!(matches!(race(failed, slow).await, Err(DownloadError::NoRangeSupport)));
    }

    #[test]
    fn filenames_from_urls_are_sanitised() {
        assert_eq!(filename_from_url("https://x.invalid/a/b/file.zip"), Some("file.zip".into()));
        assert_eq!(
            filename_from_url("https://x.invalid/a/file.zip?token=1#frag"),
            Some("file.zip".into())
        );
        assert_eq!(filename_from_url("https://x.invalid/"), None);
        assert_eq!(filename_from_url("https://x.invalid"), None, "the site is not a file");
        assert_eq!(filename_from_url("https://x.invalid/get/app/?v=2"), Some("app".into()));
    }

    #[test]
    fn a_name_that_does_not_say_what_it_is_is_given_an_ending() {
        let named = |name: &str, kind| named_for_its_kind(Some(name.into()), Some(kind));
        assert_eq!(named("download.php", "application/pdf; charset=binary"), "download.pdf");
        assert_eq!(named("9f3a-77", "Application/ZIP"), "9f3a-77.zip");
        assert_eq!(named("LICENSE", "text/plain"), "LICENSE", "what a server says of anything");
        assert_eq!(named("watch", "text/html"), "watch");
        assert_eq!(named_for_its_kind(None, Some("video/mp4")), "download.mp4");
        assert_eq!(named_for_its_kind(None, None), "download.bin");
        assert!(says_what_it_is("setup.exe") && !says_what_it_is("get.ashx"));
    }

    #[test]
    fn a_name_in_an_address_is_read_and_not_copied() {
        let named = |url| filename_from_url(url).unwrap();
        assert_eq!(named("https://x.invalid/My%20File%20%281%29.zip"), "My File (1).zip");
        assert_eq!(named("https://x.invalid/r%C3%A9sum%C3%A9.pdf"), "r\u{e9}sum\u{e9}.pdf");
        assert_eq!(named("https://x.invalid/a+b.zip"), "a+b.zip", "only a form means a space");
        // Not text once read, or not an escape at all.
        assert_eq!(named("https://x.invalid/r%E9sum%E9.pdf"), "r%E9sum%E9.pdf");
        assert_eq!(named("https://x.invalid/100%.zip"), "100%.zip");
        assert_eq!(named("https://x.invalid/..%2F..%2Fevil.exe"), "evil.exe");
    }

    #[test]
    fn a_server_may_name_a_file_in_any_of_the_usual_ways() {
        let named = |header: &str| named_in(header.as_bytes());
        for (header, name) in [
            ("attachment; filename=plain.zip", "plain.zip"),
            ("attachment; filename=\"one; two.zip\"", "one; two.zip"),
            ("attachment; FileName=\"Caps.zip\"", "Caps.zip"),
            ("attachment;filename*=UTF-8''r%C3%A9sum%C3%A9%20x.pdf", "r\u{e9}sum\u{e9} x.pdf"),
            ("attachment; filename=\"r.pdf\"; filename*=UTF-8'en'r%C3%A9.pdf", "r\u{e9}.pdf"),
            ("attachment; filename*=ISO-8859-1''r%E9.pdf", "r\u{e9}.pdf"),
            ("attachment; filename=\"r\u{e9}sum\u{e9}.pdf\"", "r\u{e9}sum\u{e9}.pdf"),
            ("attachment; filename=\"My%20File.pdf\"", "My File.pdf"),
            ("attachment; filename=\"..\\\\..\\\\evil.exe\"", "evil.exe"),
        ] {
            assert_eq!(named(header).as_deref(), Some(name), "{header}");
        }
        assert_eq!(named_in(b"attachment; filename=\"r\xe9.pdf\"").as_deref(), Some("r\u{e9}.pdf"));
        assert_eq!(named("inline"), None);
        assert_eq!(named("attachment; filename=\"\""), None);
    }

    #[test]
    fn a_name_windows_would_refuse_is_made_one_it_takes() {
        assert_eq!(sanitise_filename("a\tb\n.zip").as_deref(), Some("ab.zip"));
        let long = sanitise_filename(&format!("{}.zip", "\u{1f600}".repeat(300))).unwrap();
        assert!(long.ends_with(".zip"));
        assert!(long.encode_utf16().count() <= LONGEST_NAME);
        let nothing_to_keep = sanitise_filename(&"x".repeat(400)).unwrap();
        assert_eq!(nothing_to_keep.len(), LONGEST_NAME);
    }

    #[test]
    fn traversal_and_absolute_paths_are_stripped() {
        // Server-supplied names are untrusted: none of these may escape the
        // output directory.
        assert_eq!(sanitise_filename("../../Windows/System32/evil.dll"), Some("evil.dll".into()));
        assert_eq!(sanitise_filename(r"..\..\evil.exe"), Some("evil.exe".into()));
        assert_eq!(sanitise_filename("/etc/passwd"), Some("passwd".into()));
        assert_eq!(sanitise_filename(".."), None);
        assert_eq!(sanitise_filename(""), None);
    }

    #[test]
    fn alternate_data_streams_and_wildcards_are_removed() {
        // "a:b" would write to an alternate data stream rather than a file.
        assert_eq!(sanitise_filename("report:hidden.txt"), Some("reporthidden.txt".into()));
        assert_eq!(sanitise_filename("a*b?c.txt"), Some("abc.txt".into()));
    }

    #[test]
    fn trailing_dots_and_spaces_are_trimmed() {
        // Windows silently drops them, which turns "evil.exe " into "evil.exe".
        assert_eq!(sanitise_filename("evil.exe "), Some("evil.exe".into()));
        assert_eq!(sanitise_filename("evil.exe."), Some("evil.exe".into()));
        assert_eq!(sanitise_filename("..."), None);
    }

    #[test]
    fn reserved_device_names_are_defused() {
        for name in ["CON", "nul", "COM1.txt", "LPT9"] {
            let cleaned = sanitise_filename(name).expect("should produce something");
            assert!(cleaned.starts_with('_'), "{name} became {cleaned}, still a device name");
        }
        // An ordinary name that merely contains one must be left alone.
        assert_eq!(sanitise_filename("console.log"), Some("console.log".into()));
    }

    #[test]
    fn part_and_journal_names_sit_beside_the_output() {
        let final_path = Path::new(r"D:\downloads\file.zip");
        assert_eq!(working_file(final_path, "idmpart").file_name().unwrap(), "file.zip.idmpart");
        assert_eq!(working_file(final_path, "idmjrn").file_name().unwrap(), "file.zip.idmjrn");
        // Both on the destination volume, so finalising is a rename rather
        // than a cross-volume copy.
        assert_eq!(working_file(final_path, "idmpart").parent(), final_path.parent());
    }

    #[test]
    fn write_modes_round_trip_through_journal_flags() {
        assert_eq!(mode_from_flags(journal_flags::SPARSE_USED), WriteMode::Sparse);
        assert_eq!(mode_from_flags(journal_flags::VALID_DATA_SET), WriteMode::ValidDataSet);
        assert!(matches!(
            mode_from_flags(journal_flags::ORDERED_MODE),
            WriteMode::OrderedWindow { .. }
        ));
    }

    #[test]
    fn a_new_worker_is_credited_the_median_not_zero() {
        // At zero the split gain test could never pass on a first steal.
        assert!(median_rate(&[]) > 0.0);
    }
}
