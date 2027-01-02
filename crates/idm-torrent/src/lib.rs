//! BitTorrent downloads, on librqbit's engine.
//!
//! Everything else this workspace fetches goes through `idm-core`: a plan, a
//! set of byte extents, claims handed to workers, one coalescing writer, one
//! journal. A torrent goes through none of it. There is no address to ask for
//! byte ranges, no server to ask; there is a swarm, a piece picker, a peer
//! wire protocol, a tracker and a DHT, and librqbit already has all of them
//! along with its own storage and resume. Reimplementing that against our
//! scheduler would be a second product's worth of work for a worse result.
//!
//! So this crate is a *translation layer*, not an engine. It turns the two
//! things a user hands over -- a magnet link or a `.torrent` -- into one
//! running torrent, and turns librqbit's statistics into the same progress
//! shape every other download in this app reports. Where the two models
//! genuinely differ, the difference is noted rather than hidden:
//!
//! * A torrent is usually *many* files under one folder, so what the rest of
//!   the app calls a filename is the torrent's folder name here.
//! * A magnet does not know its own name. It arrives with the metadata, from
//!   the swarm, seconds or minutes after the job starts. Until then there is
//!   only whatever `dn=` the link carried, or the info hash.
//! * `connections` is a count of connected peers, which is not something this
//!   side chooses. Nothing here climbs a connection count the way the HTTP
//!   scheduler does; the swarm decides.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session, SessionOptions,
    SessionPersistenceConfig, TorrentStatsState,
};

mod source;

pub use source::Source;

#[derive(Debug, thiserror::Error)]
pub enum TorrentError {
    #[error("could not start the torrent engine: {0}")]
    Session(String),
    #[error("could not read {path}: {message}")]
    Unreadable { path: String, message: String },
    #[error("{0}")]
    Refused(String),
}

type Result<T> = std::result::Result<T, TorrentError>;

/// How far along a torrent is, in the terms the rest of the app uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub phase: Phase,
    /// Verified bytes on disk. Not bytes received: a piece that failed its
    /// hash is thrown away, and counting it would show progress that later
    /// went backwards.
    pub downloaded: u64,
    /// `None` until the metadata arrives, which for a magnet means after the
    /// job has already started.
    pub total: Option<u64>,
    pub bytes_per_sec: f64,
    /// Bytes handed to other peers. Shown because a torrent is the one kind
    /// of download here that also sends.
    pub uploaded: u64,
    pub upload_bytes_per_sec: f64,
    /// Peers actually connected, as opposed to known of.
    pub peers: u32,
    /// Connected peers that already hold the whole torrent.
    ///
    /// Split out from [`Progress::peers`] because the two answer different
    /// questions: how many connections there are, and how many of them can
    /// actually supply what is missing. A swarm of forty leechers and no
    /// seeder is a download that will not finish, and a bare count hides it.
    pub seeders: u32,
    /// Connected peers still missing some of it, so still taking.
    pub leechers: u32,
    /// Distinct peers heard of so far, connected or not.
    ///
    /// The number that says *why* a torrent is slow. Twelve connected out of
    /// a hundred and forty known is a swarm that is mostly unreachable;
    /// twelve out of twelve is simply a small one.
    pub known: u32,
    /// Peers being dialled right now.
    pub connecting: u32,
    /// How long librqbit reckons is left, from its own smoothed estimate.
    ///
    /// `None` when it has no opinion, which is whenever nothing is arriving.
    pub eta: Option<std::time::Duration>,
    /// Verified bytes of each file, in the torrent's own order.
    ///
    /// Padding keeps its place here as it does in [`Listing::files`], so the
    /// two line up by index. Empty while the files are being checked and
    /// after a failure: unknown, which is not the same as zero.
    pub file_progress: Vec<u64>,
}

/// One connected peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub address: String,
    /// What it calls itself, if it said.
    pub client: Option<String>,
    /// How it is connected: "tcp", "uTP" or "socks".
    pub transport: Option<String>,
    pub fetched: u64,
    pub uploaded: u64,
    /// Whether it dialled us, rather than the other way round.
    ///
    /// The one piece of evidence there is that the listening port can be
    /// reached from outside: nothing on this side can prove that, and a
    /// stranger arriving does.
    pub incoming: bool,
}

/// What a torrent is doing, in the smallest set of states that are actually
/// distinguishable to someone looking at the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Fetching the metadata, or checking what is already on disk. Both can
    /// take a while and neither has byte progress to show, so they are one
    /// state: something is happening and no bytes are arriving yet.
    Preparing,
    Running,
    Paused,
    Finished,
    Failed(String),
}

/// What a torrent turns out to be, read before it starts.
/// One file inside a torrent.
///
/// The index is carried rather than worked out later, and that is the whole
/// point of this type. librqbit picks files by their number in the torrent's
/// own list, and that list includes the padding below -- filler a torrent
/// uses to line real files up with piece boundaries, which nobody chose and
/// nobody wants to see. Hiding the padding and then counting what is left
/// would hand librqbit numbers that mean something else, and the mistake
/// would surface as a torrent that fetched the wrong half of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    /// Where this file sits in the torrent's own list, padding included.
    pub index: usize,
    /// The path inside the torrent, separators and all.
    pub path: String,
    pub length: u64,
    /// Filler between real files. Keeps its index; deserves no row.
    pub padding: bool,
}

///
/// Carries the resolved metadata so starting it needs no second lookup --
/// see [`Torrents::start_listed`].
pub struct Listing {
    /// The torrent's own name: one file's name, or the folder a set of files
    /// goes in.
    pub name: String,
    pub total: u64,
    pub file_count: usize,
    /// Every file in the torrent, in the torrent's own order.
    ///
    /// Kept so somebody can be asked which of them they actually want. A
    /// torrent is often a season beside a folder of samples nobody wants,
    /// and taking the lot because the list was thrown away is the difference
    /// between a download and an afternoon.
    pub files: Vec<ListedFile>,
    /// The largest file in the torrent, which is what it is really *for*.
    ///
    /// The name to judge a torrent's kind by. A release is a film of two
    /// gigabytes next to subtitles of forty kilobytes, and the torrent's own
    /// name is a folder name with no extension at all, so neither of those
    /// answers the question.
    pub principal_file: Option<String>,
    /// Which torrent this is, as the 40-character hex info hash.
    ///
    /// The name the torrent engine files its own resume data under, which
    /// is why it is carried all the way out to the database: a job that
    /// records this can be matched against what the engine restored at
    /// startup, and everything else can be forgotten.
    pub info_hash: String,
    /// The files the link itself asked for, when it asked for any.
    ///
    /// A magnet may carry `so=`, naming the files whoever wrote it meant.
    /// Offered as the starting point of the question rather than acted on:
    /// it is somebody else's opinion about what this person wants.
    pub suggested: Option<Vec<usize>>,
    /// The `.torrent`, as the swarm or the file supplied it.
    bytes: bytes::Bytes,
    /// Peers met while looking the metadata up, so the real start is warm.
    peers: Vec<std::net::SocketAddr>,
    /// Web servers that hold the same files, which are fetched from as well.
    web_seeds: Vec<url::Url>,
}

impl Listing {
    /// Adds the web servers `source` names itself.
    ///
    /// A magnet's are in the link and nowhere else, so a listing read from
    /// what the swarm or the session had to say does not know of them.
    pub fn with_web_seeds_of(mut self, source: &Source) -> Self {
        if let Source::Magnet(address) = source {
            for seed in source::web_seeds(address) {
                if !self.web_seeds.contains(&seed) {
                    self.web_seeds.push(seed);
                }
            }
        }
        self
    }

    /// Whether this is one bare file rather than a folder of them.
    ///
    /// Not the same as holding one file: a torrent can be a folder with a
    /// single file inside, and that one is still a folder.
    pub fn is_one_file(&self) -> bool {
        matches!(self.files.as_slice(), [only] if only.path == self.name)
    }
}

impl std::fmt::Debug for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listing")
            .field("name", &self.name)
            .field("total", &self.total)
            .field("file_count", &self.file_count)
            .field("principal_file", &self.principal_file)
            .field("info_hash", &self.info_hash)
            .finish_non_exhaustive()
    }
}

/// Checks a choice of files against the torrent it was made from.
///
/// librqbit refuses an index past the end by itself, but the complaint it
/// raises names a number and not the thing that went wrong. An empty choice
/// it accepts, and that is the worse one: it would start a torrent that
/// fetches nothing and sits at zero, which reads as a download that failed
/// silently rather than as the mistake it is. Both are better answered here,
/// where the torrent is still in hand to say how many files it actually has.
fn vet_selection(listing: &Listing, chosen: &[usize]) -> Result<Vec<usize>> {
    let mut picked = chosen.to_vec();
    picked.sort_unstable();
    picked.dedup();

    if picked.is_empty() {
        return Err(TorrentError::Refused("no files were chosen from that torrent".into()));
    }
    if let Some(past) = picked.iter().find(|index| **index >= listing.files.len()) {
        return Err(TorrentError::Refused(format!(
            "that torrent has {} files, so there is no file {past}",
            listing.files.len()
        )));
    }
    Ok(picked)
}

/// What librqbit objected to, with whatever that was down to.
///
/// Its errors come in layers, and the outer one alone is "error opening
/// film.bin", without the "there is not enough space on the disk" under it.
fn refused(error: impl std::fmt::Display) -> TorrentError {
    TorrentError::Refused(format!("{error:#}"))
}

/// What a torrent waits for before it asks anybody for data: the app's own
/// speed limit, whatever that is made of. See `vendor/librqbit/CHANGES.md`.
pub use librqbit::limits::DownloadGate as Gate;

/// How the session meets the rest of the internet.
///
/// Gathered into one argument rather than five, because every one of these is
/// read at exactly the same moment -- when the session is built -- and a
/// function taking five scalars in a row is a function whose arguments get
/// swapped eventually.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connectivity {
    /// The port to accept peers on. Zero asks the operating system.
    pub port: u16,
    /// Whether to ask the router to forward that port over UPnP.
    pub forward_port: bool,
    /// Whether to speak uTP as well as TCP.
    pub utp: bool,
    /// Trackers to add to every public torrent. Already vetted; see
    /// [`vet_trackers`].
    pub trackers: Vec<String>,
}

/// Checks tracker addresses before they reach a session.
///
/// Returned trimmed, in order, with blanks dropped, so that a box somebody
/// typed into with a stray empty line does not become a refusal. Anything
/// that is not a tracker address is a refusal, with the offending line in
/// the message: silently dropping it would leave somebody watching a torrent
/// find no peers and no reason why.
///
/// The three schemes are the ones trackers actually speak. `udp` is the
/// common one and is the reason this cannot simply defer to the http vetting
/// used elsewhere in the app.
pub fn vet_trackers(lines: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut vetted = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parsed = url::Url::parse(line).map_err(|_| format!("{line} is not an address"))?;
        if !matches!(parsed.scheme(), "http" | "https" | "udp") {
            return Err(format!("{line} is not an http, https or udp tracker"));
        }
        if parsed.host_str().is_none() {
            return Err(format!("{line} names no host"));
        }
        vetted.push(line.to_owned());
    }
    Ok(vetted)
}

/// This crate's version as librqbit wants it for a peer id.
///
/// The workspace version, so the swarm is told what is actually running
/// rather than a number somebody has to remember to bump. Anything that does
/// not parse becomes zero rather than a panic: an odd version string is not
/// a reason to refuse to download.
fn version_quad() -> (u8, u8, u8, u8) {
    let mut parts = env!("CARGO_PKG_VERSION").split(['.', '-', '+']);
    let mut next = || parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (next(), next(), next(), next())
}

/// The app's single BitTorrent session.
///
/// One per process, not one per torrent. A session owns a listening socket, a
/// DHT node and a peer id; starting one per download would open a port per
/// download, run that many DHT nodes, and introduce itself to one swarm as
/// several unrelated clients.
pub struct Torrents {
    session: Arc<Session>,
    /// Set once a peer from outside has dialled in; see
    /// [`Torrents::has_been_reached`].
    reached: std::sync::atomic::AtomicBool,
}

impl Torrents {
    /// Starts the session.
    ///
    /// Deliberately not called until the first torrent is added: someone who
    /// never uses one should not have this app listening on a port, joining a
    /// DHT or announcing itself to anybody.
    ///
    /// `gate` is for the torrents it puts back by itself from the last run,
    /// until each is asked for and given one of its own.
    pub async fn start(
        state_dir: &Path,
        download_dir: PathBuf,
        how: &Connectivity,
        gate: Arc<dyn Gate>,
    ) -> Result<Self> {
        let options = |port: u16| SessionOptions {
            // librqbit's own resume data -- which pieces are verified, which
            // torrents were running -- kept beside this app's other state
            // rather than in librqbit's default per-OS folder, so everything
            // belonging to this app is in one place and uninstalling takes
            // it all.
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(state_dir.join("torrents")),
            }),
            // The DHT keeps a routing table of its own, and left to itself
            // writes it to librqbit's per-OS config folder -- outside
            // everything above, which made the sentence above false. Named
            // here so it is not.
            dht: Some(librqbit::DhtSessionConfig {
                persistence: Some(librqbit::dht::DhtPersistenceConfig {
                    config_filename: Some(state_dir.join("dht.json")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            // Accept peers, which until 0.4.0 this app did not do at all.
            //
            // Without a listener a client can still download -- it dials
            // out to everyone -- but it can never be dialled, and the other
            // peer in any pair that cannot dial out either is lost to it.
            // Worse than the lost connections was what the silence said: no
            // socket means no port to advertise, so every DHT and local
            // announce went out with no port on it, and trackers were given
            // librqbit's hard-coded fallback of 4240, which nothing was
            // behind. The swarm was being told where to find a door that
            // did not exist.
            listen: Some(librqbit::ListenerOptions {
                mode: if how.utp {
                    librqbit::ListenerMode::TcpAndUtp
                } else {
                    librqbit::ListenerMode::TcpOnly
                },
                listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, port).into(),
                // A door on this machine is not a door on the internet when
                // there is a router in between, which domestically there
                // always is.
                enable_upnp_port_forwarding: how.forward_port,
                ..Default::default()
            }),
            // Appended to every torrent that is not private; librqbit checks
            // the private flag itself and leaves such a torrent's trackers
            // alone, which is the whole reason this is safe to offer.
            trackers: how.trackers.iter().filter_map(|line| url::Url::parse(line).ok()).collect(),
            // Say who we are. Left alone this announces itself as `rqbit`
            // with a matching peer id, which is true of the engine and not
            // of the program -- and a tracker that counts clients, or
            // refuses ones it cannot place, is counting the wrong thing.
            peer_id: Some(librqbit::generate_azereus_style(*b"DP", version_quad())),
            client_name_and_version: Some(format!("DivinePulse {}", env!("CARGO_PKG_VERSION"))),
            // Resume without re-hashing every piece already on disk. A full
            // verify of a large torrent is minutes of disk for an answer
            // librqbit wrote down when it stopped.
            fastresume: true,
            // Unlimited upward at the start, because starting is downloading.
            // `set_upload_limit` is what changes that once seeding begins.
            download_gate: Some(Arc::clone(&gate)),
            ..Default::default()
        };

        let session = open(download_dir, how.port, options).await?;
        // What it put back from last time waits to be asked for. Going by its
        // own records it would carry on with a torrent whose row says Paused,
        // and with one the app was closed on that nobody has started again.
        let held: Vec<_> = session
            .with_torrents(|torrents| torrents.map(|(_, torrent)| Arc::clone(torrent)).collect());
        for torrent in held {
            if !torrent.is_paused()
                && let Err(error) = session.pause(&torrent).await
            {
                tracing::debug!(%error, "could not hold a torrent back");
            }
        }
        Ok(Self { session, reached: Default::default() })
    }

    /// A torrent held from an earlier run, without asking anybody about it.
    ///
    /// A magnet otherwise has to find somebody who knows what it is all over
    /// again, and a `.torrent` has mostly been deleted from the Downloads
    /// folder by then: the download was half done and could not go on.
    pub async fn inspect_held(&self, info_hash: &str) -> Option<Listing> {
        let bytes = self.session.with_torrents(|torrents| {
            for (_, held) in torrents {
                if held.info_hash().as_string().eq_ignore_ascii_case(info_hash) {
                    return held.metadata.load().as_ref().map(|known| known.torrent_bytes.clone());
                }
            }
            None
        })?;
        self.inspect_bytes(bytes).await.ok()
    }

    /// Reads a `.torrent` that has been fetched already.
    pub async fn inspect_bytes(&self, bytes: bytes::Bytes) -> Result<Listing> {
        self.list(AddTorrent::from_bytes(bytes), "torrent".to_owned()).await
    }

    /// The port this is listening on, if any.
    ///
    /// The one actually bound and announced, which is not always the one
    /// asked for: when that is taken, any free one is used instead. It is
    /// `None` on an [`offline`](Self::offline) session.
    ///
    /// It says nothing about whether the internet can reach it. That is
    /// between this machine and its router, librqbit does not report how the
    /// UPnP request went, and nothing here can find out by asking. See
    /// [`Torrents::has_been_reached`] for the evidence there is.
    pub fn listening_on(&self) -> Option<u16> {
        self.session.announce_port()
    }

    /// Whether a peer out on the internet has ever dialled in.
    ///
    /// A yes settles the question of whether the port is reachable, and is
    /// remembered for as long as the session lasts. A no settles nothing: a
    /// quiet torrent gives nobody a reason to call. Another machine on the
    /// same network does not count, since it never crossed the router.
    pub fn has_been_reached(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.reached.load(Relaxed) {
            return true;
        }
        let reached = self.session.with_torrents(|torrents| {
            for (_, torrent) in torrents {
                let Some(live) = torrent.live() else { continue };
                let peers = live.per_peer_stats_snapshot(Default::default()).peers;
                if peers.iter().any(|(address, peer)| {
                    peer.counters.incoming_connections > 0 && came_from_outside(address)
                }) {
                    return true;
                }
            }
            false
        });
        self.reached.store(reached, Relaxed);
        reached
    }

    /// Which torrent an address names, without asking the swarm.
    ///
    /// For the startup sweep, which has to know what a download still in
    /// flight is holding *before* that download runs -- a torrent somebody
    /// paused last week records nothing until they resume it, and a sweep
    /// that waited for that would never run at all.
    ///
    /// Both free. A magnet carries its hash in the link. A `.torrent` is the
    /// metadata, so reading it settles the question with no network at all:
    /// librqbit answers a list-only request from the file and returns before
    /// it goes looking for anybody.
    ///
    /// `None` for an `http` address of a `.torrent`, which would mean
    /// fetching it. Not worth a request at startup, and the cost of not
    /// knowing is one torrent kept that could have gone.
    pub async fn hash_of(&self, source: &Source) -> Option<String> {
        if let Some(declared) = source.declared_hash() {
            return Some(declared);
        }
        if !matches!(source, Source::File(_)) {
            return None;
        }
        self.inspect(source).await.ok().map(|listing| listing.info_hash)
    }

    /// Drops every torrent the engine restored that no job claims.
    ///
    /// librqbit keeps its own resume folder and re-adds everything in it the
    /// moment a session starts. Nothing ever took anything out: cancelling a
    /// download did, and stopping seeding only pauses, so every torrent that
    /// finished and was kept stayed on librqbit's list and was opened again
    /// at each launch -- spending on ones long done the connectivity the
    /// download in front of you wants.
    ///
    /// `claimed` is the hashes of downloads still in flight, in the hex form
    /// [`Listing::info_hash`] carries. Those keep their place and so keep
    /// their verified pieces, which is the whole reason this is selective
    /// rather than a wipe: forgetting a part-finished torrent would cost a
    /// full re-hash of everything already on disk.
    ///
    /// Files are never touched -- `remove(false)` -- because a torrent in
    /// that folder may well be seeding, or sitting complete in somebody's
    /// downloads. This forgets bookkeeping, nothing else.
    ///
    /// Returns how many were forgotten, for the log.
    pub async fn forget_unclaimed(
        &self,
        claimed: &std::collections::HashSet<String>,
    ) -> Result<usize> {
        // Collected before anything is removed: `with_torrents` holds a read
        // lock on the very table `delete` writes to.
        let strangers: Vec<_> = self.session.with_torrents(|torrents| {
            torrents
                .filter(|(_, torrent)| !claimed.contains(&torrent.info_hash().as_string()))
                .map(|(id, _)| id)
                .collect()
        });

        let mut forgotten = 0;
        for id in strangers {
            match self.session.delete(id.into(), false).await {
                Ok(()) => forgotten += 1,
                // One that will not go is not worth failing a download
                // over. It costs what it has always cost, and the next
                // start tries again.
                Err(error) => tracing::warn!(%error, %id, "could not forget an old torrent"),
            }
        }
        Ok(forgotten)
    }

    /// A session that touches no network at all.
    ///
    /// For tests — here of `inspect`, in the engine of putting an idle
    /// session away — which need a session but not a swarm. No DHT, no
    /// trackers, no listener: a test must not announce this machine to
    /// anybody.
    pub async fn offline(state_dir: &Path, download_dir: PathBuf) -> Result<Self> {
        let options = SessionOptions {
            dht: None,
            disable_trackers: true,
            listen: None,
            persistence: None,
            disable_local_service_discovery: true,
            ..Default::default()
        };
        let _ = state_dir;
        let session = Session::new_with_opts(download_dir, options)
            .await
            .map_err(|error| TorrentError::Session(format!("{error:#}")))?;
        Ok(Self { session, reached: Default::default() })
    }

    /// Reads a torrent's metadata without starting it.
    ///
    /// This exists so the destination can be settled before the first byte is
    /// written, which is the rule everywhere else in this app and the one
    /// thing a torrent makes awkward: a magnet knows neither its name nor
    /// what it contains until the swarm says, and by then a download that
    /// started straight away is already writing somewhere.
    ///
    /// For a `.torrent` or an http link this costs nothing -- the metadata is
    /// the file. For a magnet it is a swarm lookup, which is why the listing
    /// carries the resolved bytes and the peers it met: starting from those
    /// does not look anything up a second time.
    pub async fn inspect(&self, source: &Source) -> Result<Listing> {
        let listing = self.list(self.describe(source)?, source.provisional_name()).await?;
        Ok(listing.with_web_seeds_of(source))
    }

    async fn list(&self, add: AddTorrent<'_>, or_called: String) -> Result<Listing> {
        let options = AddTorrentOptions { list_only: true, ..Default::default() };
        let response = self.session.add_torrent(add, Some(options)).await.map_err(refused)?;

        let AddTorrentResponse::ListOnly(listed) = response else {
            // Defensive, and nothing more. librqbit answers `list_only`
            // from the metadata and returns before it ever looks at what
            // the session is already holding, so a torrent it has open
            // still lists here rather than being refused -- which is why
            // this says what happened instead of guessing why. It used to
            // claim the torrent was already running, which sounded
            // plausible and was not reachable.
            return Err(TorrentError::Refused("that torrent could not be read".into()));
        };

        // Numbered before anything is hidden, because the number is what
        // librqbit selects by. See `ListedFile`.
        //
        // By the names they get here, which are not always the torrent's.
        let files: Vec<ListedFile> = listed
            .info
            .iter_file_details()
            .zip(librqbit::local_names(&listed.info))
            .enumerate()
            .map(|(index, (file, path))| ListedFile {
                index,
                path: path.to_string_lossy().into_owned(),
                length: file.len,
                padding: file.attrs().padding,
            })
            .collect();

        // The largest file decides what the torrent *is*. A single-file
        // torrent is its one file; a release is a video of two gigabytes
        // beside subtitles of forty kilobytes, and calling that collection
        // "subtitles" because of what sorts last would be absurd.
        let principal =
            files.iter().filter(|file| !file.padding).max_by_key(|file| file.length).and_then(
                |file| {
                    std::path::Path::new(&file.path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                },
            );

        let one_file = listed.info.info().files.is_none();
        Ok(Listing {
            name: match files.first() {
                Some(only) if one_file => only.path.clone(),
                _ => listed.info.name().map(|name| name.into_owned()).unwrap_or(or_called),
            },
            total: listed.info.lengths().total_length(),
            file_count: files.len(),
            principal_file: principal,
            info_hash: listed.info_hash.as_string(),
            suggested: listed.only_files,
            files,
            web_seeds: librqbit::web_seeds_in(&listed.torrent_bytes),
            bytes: listed.torrent_bytes,
            peers: listed.seen_peers,
        })
    }

    /// How librqbit should be handed this source.
    fn describe(&self, source: &Source) -> Result<AddTorrent<'static>> {
        Ok(match source {
            Source::Magnet(address) | Source::Metadata(address) => {
                AddTorrent::from_url(address.clone())
            }
            Source::File(path) => {
                let bytes = std::fs::read(path).map_err(|error| TorrentError::Unreadable {
                    path: path.display().to_string(),
                    message: error.to_string(),
                })?;
                AddTorrent::from_bytes(bytes)
            }
        })
    }

    /// Starts a torrent already read by [`Torrents::inspect`].
    ///
    /// From the listing's own bytes and peers, so nothing is looked up twice
    /// and the swarm is not asked for metadata it has already given.
    /// `only_files` names which of [`Listing::files`] to fetch, by index.
    /// `None` takes the torrent whole, which is what happens when nobody is
    /// asked.
    ///
    /// Files go directly into `output_dir`, with no folder made for the
    /// torrent: librqbit adds one only when it is left to pick the place
    /// itself. A caller with a torrent of several files wants to have named
    /// one -- see [`Listing::is_one_file`].
    ///
    /// Everything it fetches waits for `gate`, from the first block on.
    pub async fn start_listed(
        &self,
        listing: &Listing,
        output_dir: &Path,
        only_files: Option<&[usize]>,
        gate: Arc<dyn Gate>,
    ) -> Result<Torrent> {
        let chosen = only_files.map(|chosen| vet_selection(listing, chosen)).transpose()?;
        let torrent = self
            .add_bytes(
                AddTorrent::from_bytes(listing.bytes.clone()),
                output_dir,
                Some(listing.peers.clone()),
                chosen,
                Some(gate),
            )
            .await?;
        torrent.handle.set_web_seeds(listing.web_seeds.clone());
        Ok(torrent)
    }

    /// Adds a torrent and starts it, without asking anybody anything.
    ///
    /// Whole, except that a magnet carrying `so=` gets the files that names:
    /// librqbit applies it whenever no choice is passed. The engine goes
    /// through [`Torrents::inspect`] and [`Torrents::start_listed`] instead,
    /// where the same list is only a suggestion.
    pub async fn add(&self, source: &Source, output_dir: &Path) -> Result<Torrent> {
        let add = self.describe(source)?;
        self.add_bytes(add, output_dir, None, None, None).await
    }

    async fn add_bytes(
        &self,
        add: AddTorrent<'_>,
        output_dir: &Path,
        initial_peers: Option<Vec<std::net::SocketAddr>>,
        only_files: Option<Vec<usize>>,
        gate: Option<Arc<dyn Gate>>,
    ) -> Result<Torrent> {
        let options = AddTorrentOptions {
            initial_peers,
            // Padding is deliberately not added back in. It holds no data of
            // anybody's -- it exists to line real files up with piece
            // boundaries -- so a choice that leaves it out is a choice to
            // fetch exactly what was asked for.
            only_files,
            output_folder: Some(output_dir.display().to_string()),
            // Required to resume at all: librqbit will not write into files
            // that already exist without it, and a half-finished torrent is
            // nothing but files that already exist. The risk it names -- that
            // this writes on top of what is there -- is the same risk any
            // resume carries, and every piece is hash-checked before it
            // counts, so a file that does not belong to this torrent is
            // detected rather than quietly trusted.
            overwrite: true,
            ..Default::default()
        };

        // Held already is the ordinary case after a restart: librqbit put it
        // back from its own records before anybody asked for it, and every
        // option above is then ignored. Not so one that is over. A torrent
        // that failed stays failed for as long as it is held, and one that
        // finished stays finished though its files have been deleted since.
        if let AddTorrent::TorrentFileBytes(bytes) = &add
            && let Ok(named) = librqbit::torrent_from_bytes(bytes)
            && let Some(held) = self.session.get(named.info_hash.into())
            && (held.stats().finished || matches!(held.stats().state, TorrentStatsState::Error))
        {
            self.session.delete(held.id().into(), false).await.map_err(refused)?;
        }

        // The gate is set on either.
        let handle = self
            .session
            .add_torrent(add, Some(options))
            .await
            .map_err(refused)?
            .into_handle()
            .ok_or_else(|| TorrentError::Refused("the torrent was listed, not started".into()))?;

        if let Some(gate) = gate {
            handle.set_download_gate(gate);
        }
        Ok(Torrent { session: Arc::clone(&self.session), handle })
    }

    /// Stops the session, giving librqbit the chance to write its resume data.
    ///
    /// Without this the next start re-checks every piece of every unfinished
    /// torrent, because `fastresume` has nothing to read.
    pub async fn stop(&self) {
        self.session.stop().await;
    }

    /// Caps what this hands out, in bytes a second. Zero lifts the cap.
    ///
    /// The session's limit, so it covers every torrent at once: seeding two
    /// torrents under a limit of one megabyte shares that megabyte, it does
    /// not spend two. librqbit has a limit per torrent as well, but fixes it
    /// when the torrent is added, and this has to change as torrents finish.
    ///
    /// Retuned live, so nothing is torn down to change it. Told the limit it
    /// already has, it does nothing: librqbit would start the second's
    /// allowance afresh, and asking often would be a way round the limit.
    pub fn set_upload_limit(&self, bytes_per_sec: u64) {
        let limit = upload_limit(bytes_per_sec);
        if self.session.ratelimits.get_upload_bps() != limit {
            self.session.ratelimits.set_upload_bps(limit);
        }
    }

    /// What it is held to now, in bytes a second. Zero for no limit.
    pub fn upload_limit(&self) -> u64 {
        self.session.ratelimits.get_upload_bps().map_or(0, |limit| limit.get().into())
    }
}

/// Opens a session on `port`, or on any free one if that is taken.
///
/// librqbit treats a port it cannot bind as a session it cannot start, which
/// would turn another torrent client being open into every torrent here
/// failing. A port nobody forwarded is worth far more than no session: it is
/// how this app ran for its whole life before it listened at all.
///
/// The bind is the first thing librqbit does, so a refusal costs nothing and
/// leaves nothing behind. Any other failure simply happens again and is
/// reported from the second attempt.
async fn open(
    download_dir: PathBuf,
    port: u16,
    options: impl Fn(u16) -> SessionOptions,
) -> Result<Arc<Session>> {
    let session = match Session::new_with_opts(download_dir.clone(), options(port)).await {
        Err(error) if port != 0 => {
            tracing::warn!(%error, port, "could not start on that port; trying any free one");
            Session::new_with_opts(download_dir, options(0)).await
        }
        outcome => outcome,
    };
    session.map_err(|error| TorrentError::Session(format!("{error:#}")))
}

/// The most this hands out, as librqbit wants it: zero is no limit.
///
/// It is left at none while anything is still *downloading*, and the caller
/// is the one who knows that. BitTorrent's choking algorithm is reciprocal:
/// throttling what this hands out throttles what the swarm hands back, so an
/// upload limit applied mid-download would quietly make the download slow.
/// Once a torrent is only seeding there is nothing left to slow down, and a
/// limit is simply somebody's connection back.
fn upload_limit(bytes_per_sec: u64) -> Option<NonZeroU32> {
    // Past what it can hold it saturates, rather than wrapping to something tiny.
    NonZeroU32::new(bytes_per_sec.try_into().unwrap_or(u32::MAX))
}

/// One running torrent.
pub struct Torrent {
    session: Arc<Session>,
    handle: Arc<ManagedTorrent>,
}

impl Torrent {
    /// The torrent's own name, once it is known.
    ///
    /// For a `.torrent` that is immediate. For a magnet it is `None` until
    /// the metadata arrives from the swarm, which is why the caller has to be
    /// able to rename a job that is already on screen.
    pub fn name(&self) -> Option<String> {
        self.handle.name()
    }

    /// Which torrent this is, as [`Listing::info_hash`] has it.
    pub fn info_hash(&self) -> String {
        self.handle.info_hash().as_string()
    }

    /// Where the files are going. Known from the start, unlike the name.
    pub fn output_folder(&self) -> PathBuf {
        self.handle.output_folder().to_owned()
    }

    pub fn progress(&self) -> Progress {
        let live = self.handle.live();
        let swarm = translate(self.handle.stats());
        // A web server that gives is one more who has it all. Left out, a
        // torrent arriving at full speed from one alone would say nobody is
        // there.
        let servers = live
            .as_ref()
            .map_or(0, |live| live.web_seeds().iter().filter(|seed| seed.working).count() as u32);
        Progress {
            // Asked of the estimator directly: the statistics carry the same
            // figure in a wrapper that can only be printed.
            eta: live.and_then(|live| live.down_speed_estimator().time_remaining()),
            peers: swarm.peers + servers,
            seeders: swarm.seeders + servers,
            ..swarm
        }
    }

    /// What has come of pieces that are not whole yet.
    ///
    /// [`Progress::downloaded`] leaves it out, because none of it is checked.
    /// Other programs count it, so a comparison with one has to.
    pub fn unchecked(&self) -> u64 {
        self.handle.live().map_or(0, |live| live.get_unchecked_bytes())
    }

    /// Changes which files are wanted, while it runs.
    ///
    /// Pieces already fetched stay fetched, and a file left out simply stops
    /// where it is. Refused while the files on disk are still being checked,
    /// which is librqbit's rule rather than this app's.
    pub async fn choose(&self, files: &[usize]) -> Result<()> {
        if matches!(self.handle.stats().state, TorrentStatsState::Initializing { .. }) {
            return Err(TorrentError::Refused(
                "the files already on disk are still being checked; try again in a moment".into(),
            ));
        }
        self.session
            .update_only_files(&self.handle, &files.iter().copied().collect())
            .await
            .map_err(refused)
    }

    /// Who is connected right now, biggest suppliers first.
    ///
    /// Web servers among them: they supply like anybody else, and somebody
    /// wondering where it all comes from wants to know.
    pub fn peers(&self) -> Vec<Peer> {
        let Some(live) = self.handle.live() else { return Vec::new() };
        let mut peers: Vec<Peer> = live
            .per_peer_stats_snapshot(Default::default())
            .peers
            .into_iter()
            .map(|(address, peer)| Peer {
                address,
                client: peer.client_name,
                transport: peer.conn_kind.map(|kind| kind.to_string()),
                fetched: peer.counters.fetched_bytes,
                uploaded: peer.counters.uploaded_bytes,
                incoming: peer.counters.incoming_connections > 0,
            })
            .chain(live.web_seeds().into_iter().filter(|seed| seed.working).map(|seed| Peer {
                // Without its path, for the reason trackers go without.
                address: seed.url.host_str().unwrap_or_default().to_owned(),
                client: Some("Web server".to_owned()),
                transport: Some(seed.url.scheme().to_owned()),
                fetched: seed.fetched_bytes,
                uploaded: 0,
                incoming: false,
            }))
            .collect();
        peers.sort_by(|a, b| b.fetched.cmp(&a.fetched).then_with(|| a.address.cmp(&b.address)));
        peers
    }

    /// The trackers it announces to, without their paths.
    ///
    /// Scheme, host and port only. A private tracker puts the account's
    /// passkey in the rest of the address, and a list somebody may
    /// screenshot to ask for help is the wrong place for it.
    pub fn trackers(&self) -> Vec<String> {
        let mut trackers: Vec<String> =
            self.handle.shared().trackers.iter().map(tracker_name).collect();
        trackers.sort();
        trackers.dedup();
        trackers
    }

    /// Fetches one file from the front, until it is all here.
    ///
    /// librqbit has no setting for this. What it has is a stream: while one
    /// is open, the pieces just ahead of the read position are wanted before
    /// any others. So this reads the file from beginning to end and throws
    /// the bytes away, waiting wherever they have not arrived yet, and the
    /// torrent downloads in the order it is read.
    ///
    /// Runs until the file is complete; dropping the future stops it, and
    /// the torrent goes back to choosing for itself.
    pub async fn fetch_in_order(&self, file: usize) -> Result<()> {
        use tokio::io::AsyncReadExt;

        let refused = |error: String| TorrentError::Refused(error);
        let mut stream = Arc::clone(&self.handle)
            .stream(file)
            .await
            .map_err(|error| refused(error.to_string()))?;
        let mut unread = vec![0u8; 256 * 1024];
        while stream.read(&mut unread).await.map_err(|error| refused(error.to_string()))? > 0 {}
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.session.pause(&self.handle).await.map_err(refused)
    }

    pub async fn resume(&self) -> Result<()> {
        // librqbit calls starting one that is running an error.
        if !self.handle.is_paused() {
            return Ok(());
        }
        self.session.unpause(&self.handle).await.map_err(refused)
    }

    /// Removes the torrent from the session, optionally with its files.
    pub async fn remove(&self, delete_files: bool) -> Result<()> {
        self.session.delete(self.handle.id().into(), delete_files).await.map_err(refused)
    }

    /// Resolves once every piece is on disk and verified.
    pub async fn wait_until_done(&self) -> Result<()> {
        self.handle.wait_until_completed().await.map_err(refused)
    }

    /// Stops taking part in the swarm, and lets go of the files.
    ///
    /// Out of the session and not only paused in it, where it would keep the
    /// files open, be put back at every start, and answer for itself as
    /// finished if the same torrent were ever wanted again.
    ///
    /// Called at completion. This is a download manager: a finished download
    /// is finished, and seeding indefinitely is not something to start doing
    /// on someone's connection without being asked. Uploading *during* the
    /// download is another matter and stays on -- see `limits`.
    pub async fn stop_seeding(&self) {
        // Gone already is what was wanted.
        if self.session.get(self.handle.id().into()).is_none() {
            return;
        }
        self.sweep_up_unwanted();
        if let Err(error) = self.remove(false).await {
            tracing::warn!(%error, "could not stop seeding a finished torrent");
        }
    }

    /// Removes the empty files left for what was not chosen.
    ///
    /// librqbit makes every file there is when it starts, wanted or not. Only
    /// one with nothing in it goes: anything else may have been there before.
    fn sweep_up_unwanted(&self) {
        let Some(wanted) = self.handle.only_files() else { return };
        let Some(known) = self.handle.metadata.load_full() else { return };
        for (index, file) in known.file_infos.iter().enumerate() {
            if wanted.contains(&index) || file.attrs.padding || file.len == 0 {
                continue;
            }
            let path = self.handle.output_folder().join(&file.relative_filename);
            if std::fs::metadata(&path).is_ok_and(|about| about.is_file() && about.len() == 0) {
                let _ = std::fs::remove_file(&path);
                // Goes only if that was all there was in it.
                if let Some(folder) = path.parent().filter(|at| *at != self.handle.output_folder())
                {
                    let _ = std::fs::remove_dir(folder);
                }
            }
        }
    }
}

/// librqbit's statistics in the shape the rest of the app speaks.
///
/// Split out and taking the stats by value so the mapping can be tested
/// without a swarm, a disk or a session: the states are where this gets
/// quietly wrong, not the arithmetic.
fn translate(stats: librqbit::TorrentStats) -> Progress {
    let live = stats.live.as_ref();
    let swarm = live.map_or((0, 0), |live| {
        swarm_split(live.snapshot.peer_stats.live, live.snapshot.peer_stats.live_seeders)
    });
    let phase = if stats.finished {
        // Checked before the state, because librqbit reports a finished
        // torrent as `Live` while it seeds and as `Paused` once stopped --
        // neither of which is what someone wants to read about a download
        // that is done.
        Phase::Finished
    } else {
        match &stats.state {
            // Stopped before it had looked at what is on the disk.
            TorrentStatsState::Initializing { paused: true } => Phase::Paused,
            TorrentStatsState::Initializing { .. } => Phase::Preparing,
            TorrentStatsState::Live => Phase::Running,
            TorrentStatsState::Paused => Phase::Paused,
            TorrentStatsState::Error => {
                Phase::Failed(stats.error.clone().unwrap_or_else(|| "the torrent failed".into()))
            }
        }
    };

    Progress {
        phase,
        downloaded: stats.progress_bytes,
        // Zero means "not known yet" rather than "an empty torrent": a magnet
        // has no idea how large it is until the metadata lands, and a bar
        // drawn against zero would read as complete.
        total: (stats.total_bytes > 0).then_some(stats.total_bytes),
        bytes_per_sec: live.map_or(0.0, |live| live.download_speed.as_bytes() as f64),
        uploaded: stats.uploaded_bytes,
        upload_bytes_per_sec: live.map_or(0.0, |live| live.upload_speed.as_bytes() as f64),
        peers: live.map_or(0, |live| live.snapshot.peer_stats.live),
        seeders: swarm.0,
        leechers: swarm.1,
        known: live.map_or(0, |live| live.snapshot.peer_stats.seen),
        connecting: live.map_or(0, |live| live.snapshot.peer_stats.connecting),
        // Not in the statistics; see [`Torrent::progress`].
        eta: None,
        file_progress: stats.file_progress,
    }
}

/// A tracker's address with nothing in it that identifies an account.
fn tracker_name(tracker: &url::Url) -> String {
    let host = tracker.host_str().unwrap_or("unknown");
    match tracker.port() {
        Some(port) => format!("{}://{host}:{port}", tracker.scheme()),
        None => format!("{}://{host}", tracker.scheme()),
    }
}

/// Whether a peer's address is one that had to cross the router to get here.
fn came_from_outside(address: &str) -> bool {
    let Ok(address) = address.parse::<std::net::SocketAddr>() else { return false };
    // A dual-stack socket reports an IPv4 caller as an IPv6 address with the
    // real one inside it.
    match address.ip().to_canonical() {
        std::net::IpAddr::V4(ip) => !(ip.is_private() || ip.is_loopback() || ip.is_link_local()),
        std::net::IpAddr::V6(ip) => {
            !(ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local())
        }
    }
}

/// Splits a count of live peers into those who can supply and those who cannot.
///
/// librqbit tallies live peers and live seeders separately, and everybody
/// live who is not a seeder is still taking. Both numbers are read a moment
/// apart, though, so a peer that finishes in between would leave seeders
/// above peers -- which a plain subtraction would turn into four billion
/// leechers, and a plain pair would report as more seeders than connections.
/// Neither is worth showing anyone, so both are clamped here.
///
/// Pulled out of [`translate`] to be testable at all: librqbit does not
/// export the live-stats type, so the only way to reach this arithmetic from
/// a test is to hand it the two numbers directly.
fn swarm_split(peers: u32, seeders: u32) -> (u32, u32) {
    (seeders.min(peers), peers.saturating_sub(seeders))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idm_net::limiter::{Purse, RateLimiter};
    use librqbit::TorrentStats;

    struct Limit(Purse);

    impl Limit {
        fn new(limiter: Arc<RateLimiter>) -> Arc<Self> {
            Arc::new(Self(Purse::new(limiter)))
        }
    }

    /// No limit of any kind.
    struct Open;

    impl Gate for Open {
        fn pass(&self, _: NonZeroU32) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::ready(()))
        }
    }

    impl Gate for Limit {
        fn pass(
            &self,
            bytes: NonZeroU32,
        ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(self.0.take(bytes.get() as usize))
        }
    }

    fn no_limit() -> Arc<dyn Gate> {
        Limit::new(Arc::default())
    }

    fn stats(state: TorrentStatsState, finished: bool) -> TorrentStats {
        TorrentStats {
            state,
            file_progress: Vec::new(),
            error: None,
            progress_bytes: 512,
            uploaded_bytes: 64,
            total_bytes: 2048,
            finished,
            live: None,
        }
    }

    /// A real multi-file torrent, made here, read back offline.
    ///
    /// `inspect` cannot be tested by constructing a `Listing` -- the part
    /// worth testing is what it reads *out* of real metadata. librqbit can
    /// make a `.torrent` from a folder, so this needs no swarm.
    async fn listing_of(files: &[(&str, usize)]) -> (tempfile::TempDir, Listing) {
        let dir = tempfile::tempdir().unwrap();
        let content = dir.path().join("Some.Release.2024");
        std::fs::create_dir_all(&content).unwrap();
        for (name, size) in files {
            std::fs::write(content.join(name), vec![b'x'; *size]).unwrap();
        }

        let made = librqbit::create_torrent(
            &content,
            librqbit::CreateTorrentOptions::default(),
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let path = dir.path().join("made.torrent");
        std::fs::write(&path, made.as_bytes().unwrap()).unwrap();

        let session = Torrents::offline(dir.path(), dir.path().join("out")).await.unwrap();
        let source = Source::parse(path.to_str().unwrap()).unwrap();
        let listing = session.inspect(&source).await.unwrap();
        session.stop().await;
        (dir, listing)
    }

    #[tokio::test]
    async fn the_largest_file_is_what_a_torrent_is_judged_by() {
        // The question this answers: which folder does a release belong in?
        // Its own name is `Some.Release.2024`, a folder name with no
        // extension, so that says nothing. The smallest file is subtitles.
        // Sorting by either would be wrong; the film decides.
        let (_dir, listing) = listing_of(&[
            ("Some.Release.2024.srt", 2_000),
            ("Some.Release.2024.mkv", 400_000),
            ("readme.nfo", 500),
        ])
        .await;

        assert_eq!(listing.name, "Some.Release.2024");
        assert_eq!(listing.file_count, 3);
        assert_eq!(listing.principal_file.as_deref(), Some("Some.Release.2024.mkv"));
        assert_eq!(listing.total, 402_500);
    }

    #[tokio::test]
    async fn a_name_windows_cannot_hold_is_changed_and_stays_in_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let session = Torrents::offline(dir.path(), dir.path().join("out")).await.unwrap();
        let file = |path: &str| {
            let bits: String = path.split('/').map(|bit| format!("{}:{bit}", bit.len())).collect();
            format!("d6:lengthi1e4:pathl{bits}ee")
        };
        let names = ["C:up.exe", "Who?.mkv", "Read.me", "read.ME", "Extras/Part 1: Dawn.mkv"];
        let files: String = names.iter().map(|name| file(name)).collect();
        let torrent = format!(
            "d4:infod5:filesl{files}e4:name4:Pack12:piece lengthi16384e6:pieces20:{}ee",
            "x".repeat(20)
        );
        let at = dir.path().join("odd.torrent");
        std::fs::write(&at, torrent).unwrap();
        let listing = session.inspect(&Source::File(at)).await.unwrap();
        let ours: Vec<&str> = listing.files.iter().map(|file| file.path.as_str()).collect();
        let wanted = ["C_up.exe", "Who_.mkv", "Read.me", "read (2).ME", r"Extras\Part 1_ Dawn.mkv"];
        assert_eq!(ours, wanted);

        let into = dir.path().join("Pack");
        let started = session.start_listed(&listing, &into, None, no_limit()).await.unwrap();
        for name in wanted {
            assert!(into.join(name).is_file(), "{name}");
        }
        started.remove(false).await.unwrap();
        session.stop().await;
    }

    #[tokio::test]
    async fn a_single_file_torrent_is_judged_by_that_file() {
        let (_dir, listing) = listing_of(&[("ubuntu-24.04.iso", 50_000)]).await;
        assert_eq!(listing.file_count, 1);
        assert_eq!(listing.files.len(), 1);
        assert_eq!(listing.principal_file.as_deref(), Some("ubuntu-24.04.iso"));
    }

    /// What a file picker has to be handed before it can offer anything.
    ///
    /// Not covered here: a torrent carrying padding files, because
    /// librqbit's own `create_torrent` cannot make one -- its options are a
    /// name, trackers and a piece length and nothing else. The invariant
    /// that matters there is written on `ListedFile` instead: the index is
    /// taken before anything is filtered, so hiding padding can never shift
    /// the numbers librqbit selects by.
    #[tokio::test]
    async fn every_file_is_listed_with_its_own_index_and_size() {
        let (_dir, listing) = listing_of(&[
            ("Some.Release.2024.mkv", 400_000),
            ("Some.Release.2024.srt", 2_000),
            ("readme.nfo", 500),
        ])
        .await;

        assert_eq!(listing.files.len(), 3);
        assert_eq!(listing.files.len(), listing.file_count, "the count and the list disagree");

        // The torrent's own numbering: dense, in order, counted from zero.
        for (place, file) in listing.files.iter().enumerate() {
            assert_eq!(file.index, place, "{:?}", listing.files);
            assert!(!file.path.is_empty(), "a file with no path: {file:?}");
        }

        let mut sizes: Vec<u64> = listing.files.iter().map(|file| file.length).collect();
        sizes.sort_unstable();
        assert_eq!(sizes, vec![500, 2_000, 400_000]);
        // And the whole is the sum of its parts, so nothing was left out.
        assert_eq!(sizes.iter().sum::<u64>(), listing.total);
    }

    #[tokio::test]
    async fn a_choice_of_files_is_tidied_before_it_is_used() {
        let (_dir, listing) =
            listing_of(&[("a.mkv", 400_000), ("b.srt", 2_000), ("c.nfo", 500)]).await;

        // Out of order and saying the same thing twice is what a list of
        // ticked boxes looks like; librqbit should be handed neither.
        assert_eq!(vet_selection(&listing, &[2, 0, 2]).unwrap(), vec![0, 2]);
    }

    #[tokio::test]
    async fn choosing_nothing_is_refused_rather_than_started() {
        // The trap: librqbit accepts an empty choice and then fetches
        // nothing, which looks like a download that failed without saying
        // so rather than like the mistake it is.
        let (_dir, listing) = listing_of(&[("a.mkv", 400_000)]).await;

        let refused = vet_selection(&listing, &[]).unwrap_err();
        assert!(format!("{refused}").contains("no files were chosen"), "{refused}");
    }

    #[tokio::test]
    async fn choosing_a_file_that_is_not_there_says_how_many_there_are() {
        let (_dir, listing) = listing_of(&[("a.mkv", 400_000), ("b.srt", 2_000)]).await;

        let refused = vet_selection(&listing, &[0, 7]).unwrap_err();
        let said = format!("{refused}");
        assert!(said.contains("has 2 files"), "{said}");
        assert!(said.contains("no file 7"), "{said}");
    }

    #[test]
    fn fetching_metadata_and_checking_files_are_one_waiting_state() {
        assert_eq!(
            translate(stats(TorrentStatsState::Initializing { paused: false }, false)).phase,
            Phase::Preparing
        );
    }

    #[test]
    fn a_finished_torrent_reads_as_finished_whatever_the_swarm_state_says() {
        // The trap this guards: librqbit keeps a completed torrent `Live`
        // while it seeds, and moves it to `Paused` once stopped. Reading the
        // state alone would show a finished download as running, and then as
        // paused, which invites someone to press resume on it.
        for state in [TorrentStatsState::Live, TorrentStatsState::Paused] {
            assert_eq!(translate(stats(state, true)).phase, Phase::Finished);
        }
    }

    #[test]
    fn a_torrent_that_is_merely_paused_is_not_mistaken_for_finished() {
        assert_eq!(translate(stats(TorrentStatsState::Paused, false)).phase, Phase::Paused);
    }

    #[test]
    fn a_failure_carries_the_reason_it_gave() {
        let mut failing = stats(TorrentStatsState::Error, false);
        failing.error = Some("no peers would talk to us".into());
        assert_eq!(translate(failing).phase, Phase::Failed("no peers would talk to us".into()));
    }

    #[test]
    fn a_failure_without_a_reason_still_says_something() {
        let Phase::Failed(reason) = translate(stats(TorrentStatsState::Error, false)).phase else {
            panic!("should have failed");
        };
        assert!(!reason.is_empty());
    }

    #[test]
    fn an_unknown_size_is_absent_rather_than_zero() {
        // A magnet knows nothing about its own size until the metadata
        // arrives. Reported as 0 it would divide into a full progress bar.
        let mut unknown = stats(TorrentStatsState::Initializing { paused: false }, false);
        unknown.total_bytes = 0;
        assert_eq!(translate(unknown).total, None);
    }

    #[test]
    fn with_no_live_peers_there_is_no_speed_and_no_peer_count() {
        let idle = translate(stats(TorrentStatsState::Paused, false));
        assert_eq!(idle.bytes_per_sec, 0.0);
        assert_eq!(idle.peers, 0);
    }

    #[test]
    fn progress_is_the_verified_bytes_and_the_upload_is_kept_separate() {
        let running = translate(stats(TorrentStatsState::Live, false));
        assert_eq!(running.downloaded, 512);
        assert_eq!(running.total, Some(2048));
        assert_eq!(running.uploaded, 64);
    }

    /// A file in a folder of its own, and the torrent of it.
    async fn something_to_share(dir: &Path, size: usize) -> (PathBuf, Vec<u8>, Vec<u8>) {
        let shared = dir.join("shared");
        std::fs::create_dir(&shared).unwrap();
        let body: Vec<u8> =
            (0..size as u32).map(|n| (n.wrapping_mul(2654435761) >> 24) as u8).collect();
        std::fs::write(shared.join("film.bin"), &body).unwrap();
        let made = librqbit::create_torrent(
            &shared.join("film.bin"),
            librqbit::CreateTorrentOptions { piece_length: Some(2 << 20), ..Default::default() },
            &librqbit::spawn_utils::BlockingSpawner::new(2),
        )
        .await
        .unwrap();
        (shared, body, made.as_bytes().unwrap().to_vec())
    }

    /// Somebody who has all of it and gives it away at `speed`, on this
    /// machine and nowhere else: no DHT, no trackers.
    async fn sharer(
        shared: &Path,
        torrent: &[u8],
        speed: Option<u32>,
    ) -> (Arc<Session>, std::net::SocketAddr) {
        let options = SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: speed.and_then(NonZeroU32::new),
                download_bps: None,
            },
            listen: Some(librqbit::ListenerOptions {
                mode: librqbit::ListenerMode::TcpOnly,
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let session = Session::new_with_opts(shared.to_owned(), options).await.unwrap();
        let has_it = AddTorrentOptions {
            output_folder: Some(shared.display().to_string()),
            overwrite: true,
            ..Default::default()
        };
        let seed = session
            .add_torrent(AddTorrent::from_bytes(torrent.to_vec()), Some(has_it))
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        seed.wait_until_completed().await.unwrap();
        let port = session.listen_addr().unwrap().port();
        (session, (std::net::Ipv4Addr::LOCALHOST, port).into())
    }

    /// What it comes to in the end, given ten seconds.
    async fn comes_to(torrent: &Torrent) -> Phase {
        for _ in 0..400 {
            let phase = torrent.progress().phase;
            if matches!(phase, Phase::Finished | Phase::Failed(_)) {
                return phase;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        torrent.progress().phase
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_finished_torrent_can_be_fetched_again_and_a_failed_one_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, body, torrent) = something_to_share(dir.path(), 6 << 20).await;
        let (_sharer, door) = sharer(&shared, &torrent, None).await;
        let got = dir.path().join("got");
        std::fs::create_dir(&got).unwrap();
        let file = got.join("film.bin");
        let taker = Torrents::offline(dir.path(), got.clone()).await.unwrap();
        let start = async || {
            let bytes = AddTorrent::from_bytes(torrent.clone());
            taker.add_bytes(bytes, &got, Some(vec![door]), None, Some(no_limit())).await.unwrap()
        };

        // Something else has hold of the file, and then not.
        std::fs::write(&file, b"").unwrap();
        let other = std::fs::OpenOptions::new().read(true).write(true).open(&file).unwrap();
        other.lock().unwrap();
        let first = start().await;
        let Phase::Failed(why) = comes_to(&first).await else { panic!("it could not write") };
        assert!(why.contains("os error"), "{why}");
        drop(other);
        let second = start().await;
        assert_eq!(comes_to(&second).await, Phase::Finished);
        assert!(std::fs::read(&file).unwrap() == body);

        // Kept, stopped, deleted by whoever it belongs to, wanted again.
        second.stop_seeding().await;
        std::fs::remove_file(&file).unwrap();
        let third = start().await;
        assert_eq!(comes_to(&third).await, Phase::Finished);
        assert!(std::fs::read(&file).is_ok_and(|again| again == body), "there is nothing there");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_and_a_download_share_one_limit_evenly() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        use std::time::Duration;

        const LIMIT: u64 = 4 << 20;
        let dir = tempfile::tempdir().unwrap();
        let (shared, _, torrent) = something_to_share(dir.path(), 40 << 20).await;
        let (_sharer, door) = sharer(&shared, &torrent, None).await;

        let everything = Arc::new(RateLimiter::new(LIMIT));
        let read = Arc::new(AtomicU64::new(0));
        // Over eight connections, as a download is.
        let own = Arc::new(RateLimiter::within(0, Arc::clone(&everything)));
        let mut download = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let mut reader = idm_net::limiter::Reader::new(Some(Arc::clone(&own)));
            let read = Arc::clone(&read);
            download.spawn(async move {
                loop {
                    reader.took(64 << 10).await;
                    read.fetch_add(64 << 10, Relaxed);
                }
            });
        }
        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let gate = Limit::new(Arc::new(RateLimiter::within(0, everything)));
        let running = taker
            .add_bytes(
                AddTorrent::from_bytes(torrent),
                &dir.path().join("got"),
                Some(vec![door]),
                None,
                Some(gate),
            )
            .await
            .unwrap();
        let bytes =
            || (running.peers().iter().map(|peer| peer.fetched).sum::<u64>(), read.load(Relaxed));
        while bytes().0 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (before, started) = (bytes(), std::time::Instant::now());
        tokio::time::sleep(Duration::from_secs(4)).await;
        let (after, seconds) = (bytes(), started.elapsed().as_secs_f64());
        download.abort_all();

        let part = |now: u64, then: u64| (now - then) as f64 / seconds / LIMIT as f64;
        let (torrent, download) = (part(after.0, before.0), part(after.1, before.1));
        println!("of the limit: torrent {torrent:.3}, download {download:.3}");
        assert!((0.85..1.08).contains(&(torrent + download)), "{torrent:.3} + {download:.3}");
        assert!((0.35..0.65).contains(&torrent), "{torrent:.3}");
    }

    /// Two sessions on this machine and nobody else: no DHT, no trackers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_limit_changed_while_a_torrent_runs_takes_hold() {
        use std::time::Duration;

        const SIZE: usize = 24 << 20;
        let dir = tempfile::tempdir().unwrap();
        let (shared, body, torrent) = something_to_share(dir.path(), SIZE).await;
        let (_sharer, door) = sharer(&shared, &torrent, None).await;

        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let limit = Arc::new(RateLimiter::new(1 << 20));
        let running = taker
            .add_bytes(
                AddTorrent::from_bytes(torrent),
                &dir.path().join("got"),
                Some(vec![door]),
                None,
                Some(Limit::new(Arc::clone(&limit))),
            )
            .await
            .unwrap();
        while running.progress().downloaded == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        let held = running.progress().downloaded;
        assert!(held < 8 << 20, "{held} bytes in three seconds at a megabyte a second");

        limit.set_rate(0);
        tokio::time::timeout(Duration::from_secs(10), running.wait_until_done())
            .await
            .expect("sixteen megabytes would take sixteen seconds under the old limit")
            .unwrap();
        assert_eq!(std::fs::read(dir.path().join("got").join("film.bin")).unwrap(), body);
    }

    /// How much is fetched twice when one peer is quick and the others are not,
    /// which is an ordinary swarm. Printed as well as checked.
    #[tokio::test(flavor = "multi_thread")]
    async fn slow_peers_cost_little_beside_a_quick_one() {
        const SIZE: usize = 64 << 20;
        let dir = tempfile::tempdir().unwrap();
        let (shared, body, torrent) = something_to_share(dir.path(), SIZE).await;
        let (mut sharers, mut doors) = (Vec::new(), Vec::new());
        for speed in [12 << 20, 300 << 10, 300 << 10, 300 << 10, 300 << 10, 300 << 10] {
            let (sharer, door) = sharer(&shared, &torrent, Some(speed)).await;
            sharers.push(sharer);
            doors.push(door);
        }

        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let started = std::time::Instant::now();
        let running = taker
            .add_bytes(
                AddTorrent::from_bytes(torrent),
                &dir.path().join("got"),
                Some(doors),
                None,
                None,
            )
            .await
            .unwrap();
        // Looked at all along: a peer with nothing left to give hangs up, and
        // what it sent goes from the list with it.
        let mut from = std::collections::HashMap::new();
        while running.progress().phase != Phase::Finished {
            for peer in running.peers() {
                from.insert(peer.address, peer.fetched);
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let took = started.elapsed().as_secs_f64();
        let fetched: u64 = from.values().sum();
        let extra = (fetched as f64 / SIZE as f64 - 1.0) * 100.0;
        println!("{took:.2} s, {extra:.1}% fetched twice");
        assert!(extra < 10.0, "{extra:.1}% fetched twice; it was 12 before, and 3 after");
        assert_eq!(std::fs::read(dir.path().join("got").join("film.bin")).unwrap(), body);
    }

    /// A peer with all of it that gives in turns: it takes requests, answers
    /// `each` of them, and then chokes, which throws the rest away. A moment
    /// later it unchokes again.
    async fn peer_who_takes_turns(
        torrent: &[u8],
        body: Vec<u8>,
        each: usize,
    ) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hash = librqbit::torrent_from_bytes(torrent).unwrap().info_hash;
        let pieces = body.len().div_ceil(2 << 20);
        let door = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = door.local_addr().unwrap();
        let body = Arc::new(body);
        tokio::spawn(async move {
            while let Ok((mut caller, _)) = door.accept().await {
                let body = Arc::clone(&body);
                tokio::spawn(async move {
                    let mut hello = [0u8; 68];
                    caller.read_exact(&mut hello).await?;
                    hello[20..28].fill(0);
                    hello[28..48].copy_from_slice(&hash.0);
                    hello[48..].copy_from_slice(b"-TT0001-taking--turn");
                    caller.write_all(&hello).await?;
                    let mut has = vec![0u8; pieces.div_ceil(8)];
                    for piece in 0..pieces {
                        has[piece / 8] |= 0x80 >> (piece % 8);
                    }
                    caller.write_u32(1 + has.len() as u32).await?;
                    caller.write_u8(5).await?;
                    caller.write_all(&has).await?;

                    const CHOKE: [u8; 5] = [0, 0, 0, 1, 0];
                    const UNCHOKE: [u8; 5] = [0, 0, 0, 1, 1];
                    caller.write_all(&UNCHOKE).await?;
                    let mut answered = 0;
                    loop {
                        let mut said = vec![0u8; caller.read_u32().await? as usize];
                        caller.read_exact(&mut said).await?;
                        if said.first() != Some(&6) {
                            continue;
                        }
                        if answered == each {
                            // With more asked for and not answered, which is how
                            // a turn ends.
                            caller.write_all(&CHOKE).await?;
                            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            // What had come in before it heard goes unheard too.
                            let mut unheard = [0u8; 65536];
                            while caller.try_read(&mut unheard).is_ok_and(|n| n > 0) {}
                            caller.write_all(&UNCHOKE).await?;
                            answered = 0;
                            continue;
                        }
                        let word = |at: usize| {
                            u32::from_be_bytes(said[at..at + 4].try_into().unwrap()) as usize
                        };
                        let (piece, begin, length) = (word(1), word(5), word(9));
                        let from = piece * (2 << 20) + begin;
                        caller.write_u32(9 + length as u32).await?;
                        caller.write_u8(7).await?;
                        caller.write_all(&said[1..9]).await?;
                        caller.write_all(&body[from..from + length]).await?;
                        answered += 1;
                    }
                    #[allow(unreachable_code)]
                    std::io::Result::Ok(())
                });
            }
        });
        address
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_gives_in_turns_is_asked_again_each_time() {
        // Nearly everybody in a busy swarm does. What was asked for when a turn
        // ended was waited for and never asked for again, until the peer was
        // given up on for its silence.
        let dir = tempfile::tempdir().unwrap();
        let (_, body, torrent) = something_to_share(dir.path(), 4 << 20).await;
        let door = peer_who_takes_turns(&torrent, body.clone(), 20).await;

        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let running = taker
            .add_bytes(
                AddTorrent::from_bytes(torrent),
                &dir.path().join("got"),
                Some(vec![door]),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(comes_to(&running).await, Phase::Finished);
        assert!(std::fs::read(dir.path().join("got").join("film.bin")).unwrap() == body);
    }

    /// A web server for the files in `folder`, and how often it was asked.
    ///
    /// `spoil` changes what it says to a request for a file: nothing, or
    /// bytes that are not the file's, or that there is no such thing.
    async fn web_server(
        folder: PathBuf,
        spoil: fn(&mut Vec<u8>) -> bool,
    ) -> (url::Url, Arc<std::sync::atomic::AtomicU32>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let door = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = format!("http://{}/", door.local_addr().unwrap()).parse().unwrap();
        let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counting = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut caller, _)) = door.accept().await {
                let (folder, asked) = (folder.clone(), Arc::clone(&counting));
                tokio::spawn(async move {
                    let (from, mut to) = caller.split();
                    let mut lines = BufReader::new(from).lines();
                    while let Ok(Some(request)) = lines.next_line().await {
                        let path = request.split(' ').nth(1).unwrap().replace("%20", " ");
                        let mut range = (0, 0);
                        while let Ok(Some(line)) = lines.next_line().await
                            && !line.is_empty()
                        {
                            if let Some((_, bytes)) = line.split_once("bytes=") {
                                let (from, to) = bytes.split_once('-').unwrap();
                                range = (from.parse().unwrap(), to.parse::<usize>().unwrap() + 1);
                            }
                        }
                        asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Ok(whole) = std::fs::read(folder.join(path.trim_start_matches('/')))
                        else {
                            let _ =
                                to.write_all(b"HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n").await;
                            continue;
                        };
                        let mut part = whole[range.0..range.1].to_vec();
                        if !spoil(&mut part) {
                            let _ =
                                to.write_all(b"HTTP/1.1 403 No\r\nContent-Length: 0\r\n\r\n").await;
                            continue;
                        }
                        let head = format!(
                            "HTTP/1.1 206 Part\r\nContent-Length: {}\r\n\
                             Content-Range: bytes {}-{}/{}\r\n\r\n",
                            part.len(),
                            range.0,
                            range.1 - 1,
                            whole.len()
                        );
                        let _ = to.write_all(head.as_bytes()).await;
                        let _ = to.write_all(&part).await;
                    }
                });
            }
        });
        (address, asked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_nobody_is_sharing_comes_from_the_web_server_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("web").join("a set");
        std::fs::create_dir_all(shared.join("inner")).unwrap();
        // Uneven on purpose, so that pieces lie across the files.
        let files =
            [("one.bin", 3_000_001), ("inner/two.bin", 77), ("inner/z three.bin", 5_123_456)];
        for (name, size) in files {
            let body: Vec<u8> =
                (0..size as u32).map(|n| (n.wrapping_mul(2654435761) >> 24) as u8).collect();
            std::fs::write(shared.join(name), body).unwrap();
        }
        let made = librqbit::create_torrent(
            &shared,
            librqbit::CreateTorrentOptions { piece_length: Some(1 << 18), ..Default::default() },
            &librqbit::spawn_utils::BlockingSpawner::new(2),
        )
        .await
        .unwrap();
        let (server, _) = web_server(dir.path().join("web"), |_| true).await;

        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let magnet = format!("magnet:?xt=urn:btih:{}&ws={server}", "a".repeat(40));
        let listing = taker
            .inspect_bytes(made.as_bytes().unwrap())
            .await
            .unwrap()
            .with_web_seeds_of(&Source::parse(&magnet).unwrap());
        let gate = Arc::new(Open);
        let running =
            taker.start_listed(&listing, &dir.path().join("got"), None, gate).await.unwrap();
        assert_eq!(comes_to(&running).await, Phase::Finished);
        for (name, _) in files {
            let (was, is) = (shared.join(name), dir.path().join("got").join(name));
            assert!(std::fs::read(was).unwrap() == std::fs::read(is).unwrap(), "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_web_server_that_is_no_use_is_left_alone_and_costs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, body, torrent) = something_to_share(dir.path(), 16 << 20).await;
        let (_sharer, door) = sharer(&shared, &torrent, Some(8 << 20)).await;
        let (refuses, refused) = web_server(shared.clone(), |_| false).await;
        let (lies, lied) = web_server(shared.clone(), |part| {
            part.fill(7);
            true
        })
        .await;

        let taker = Torrents::offline(dir.path(), dir.path().join("got")).await.unwrap();
        let mut listing = taker.inspect_bytes(torrent.into()).await.unwrap();
        listing.peers = vec![door];
        listing.web_seeds = vec![refuses, lies];
        let gate = Arc::new(Open);
        let running =
            taker.start_listed(&listing, &dir.path().join("got"), None, gate).await.unwrap();
        assert_eq!(comes_to(&running).await, Phase::Finished);
        assert!(std::fs::read(dir.path().join("got").join("film.bin")).unwrap() == body);
        let count =
            |asked: &std::sync::atomic::AtomicU32| asked.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(count(&refused), 1);
        assert!((1..=4).contains(&count(&lied)), "asked {} times", count(&lied));
    }

    #[test]
    fn the_swarm_splits_into_who_can_supply_and_who_cannot() {
        assert_eq!(swarm_split(10, 4), (4, 6));
        assert_eq!(swarm_split(0, 0), (0, 0));
        // Everybody has it: nobody is still taking.
        assert_eq!(swarm_split(6, 6), (6, 0));
        // The two counters are read a moment apart, so a peer that finishes
        // in between can leave seeders above peers. That must not become
        // four billion leechers, nor more seeders than connections.
        assert_eq!(swarm_split(3, 5), (3, 0));
    }

    #[test]
    fn a_torrent_with_no_live_state_reports_an_empty_swarm() {
        // `live` is None while a torrent is paused or still checking files.
        // The numbers must read as nothing rather than as whatever they were.
        let quiet = translate(stats(TorrentStatsState::Paused, false));
        assert_eq!((quiet.peers, quiet.seeders, quiet.leechers), (0, 0, 0));
        assert_eq!(quiet.upload_bytes_per_sec, 0.0);
    }

    #[test]
    fn the_seed_limit_saturates_rather_than_wrapping() {
        assert_eq!(upload_limit(0), None);
        assert_eq!(upload_limit(1 << 20), NonZeroU32::new(1 << 20));
        assert_eq!(upload_limit(u64::MAX), NonZeroU32::new(u32::MAX));
    }

    /// A `.torrent` for a folder that already holds its content, which is
    /// also exactly what a part-finished torrent looks like on disk.
    async fn torrent_of(dir: &Path, name: &str, file: &str, size: usize) -> PathBuf {
        let content = dir.join(name);
        std::fs::create_dir_all(&content).unwrap();
        std::fs::write(content.join(file), vec![b'x'; size]).unwrap();

        let made = librqbit::create_torrent(
            &content,
            librqbit::CreateTorrentOptions::default(),
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        // Named after its content, not a fixed "made.torrent": two calls in
        // one directory used to overwrite each other, which quietly turned a
        // test about two torrents into a test about one.
        let path = dir.join(format!("{name}.torrent"));
        std::fs::write(&path, made.as_bytes().unwrap()).unwrap();
        path
    }

    #[tokio::test]
    async fn cancelling_a_torrent_does_not_take_its_files_with_it() {
        // The one place a cancelled torrent parts company with a cancelled
        // download. A download's `.idmpart` is scratch work nothing else
        // could want, so cancelling deletes it. A torrent writes its real
        // files, in their real place, under names that came from the
        // metadata — and because resuming means writing into files that are
        // already there, some of them may have belonged to somebody else
        // before this job existed. Reclaiming disk is not worth that risk,
        // so `remove(false)` is the call, and this is the test that it stays
        // that way.
        let dir = tempfile::tempdir().unwrap();
        let torrent_file = torrent_of(dir.path(), "Some.Release.2024", "film.mkv", 40_000).await;
        let film = dir.path().join("Some.Release.2024").join("film.mkv");

        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(torrent_file.to_str().unwrap()).unwrap();
        let torrent = session.add(&source, dir.path()).await.unwrap();

        torrent.remove(false).await.unwrap();

        assert!(film.exists(), "cancelling a torrent must leave its files alone");
        assert_eq!(
            std::fs::metadata(&film).unwrap().len(),
            40_000,
            "and must leave them whole, not truncated"
        );
        session.stop().await;
    }

    /// The sweep that stops the engine's resume folder growing without end.
    ///
    /// Two torrents in one session, one claimed and one not. The claimed one
    /// has to survive: it stands for a download still in flight, and
    /// forgetting it would throw away the verified pieces and cost a full
    /// re-hash of what is already on disk. The other has to go, because
    /// otherwise it is announced and given peer slots on every launch for
    /// the rest of the machine's life.
    #[tokio::test]
    async fn only_torrents_nothing_claims_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let keep_file = torrent_of(dir.path(), "Keep.This", "film.mkv", 20_000).await;
        let drop_file = torrent_of(dir.path(), "Finished.Long.Ago", "old.mkv", 20_000).await;

        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let keep = Source::parse(keep_file.to_str().unwrap()).unwrap();
        let gone = Source::parse(drop_file.to_str().unwrap()).unwrap();

        let kept_hash = session.inspect(&keep).await.unwrap().info_hash;
        session.add(&keep, dir.path()).await.unwrap();
        session.add(&gone, dir.path()).await.unwrap();

        let claimed = std::collections::HashSet::from([kept_hash.clone()]);
        assert_eq!(
            session.forget_unclaimed(&claimed).await.unwrap(),
            1,
            "exactly the one nothing claims should go"
        );

        // That the *right* one survived, said by the only thing that can
        // see inside the session: sweep again claiming nothing. If the
        // claimed torrent is still held there is exactly one left to
        // forget, and afterwards none.
        let nothing = std::collections::HashSet::new();
        assert_eq!(
            session.forget_unclaimed(&nothing).await.unwrap(),
            1,
            "the claimed torrent should have been kept, and is now the only one left"
        );
        assert_eq!(session.forget_unclaimed(&nothing).await.unwrap(), 0);

        session.stop().await;
    }

    #[tokio::test]
    async fn the_sweep_clears_a_backlog_rather_than_one_at_a_time() {
        // Written after the first live run forgot exactly one torrent out
        // of twenty-eight it should have taken. One is what a loop that
        // stops at the first awkward torrent looks like, so this holds the
        // whole batch: five in, one claimed, four gone, and the count
        // reported has to be the count actually removed.
        let dir = tempfile::tempdir().unwrap();
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();

        let mut hashes = Vec::new();
        for n in 0..5 {
            let file = torrent_of(dir.path(), &format!("Release.{n}"), "film.mkv", 20_000).await;
            let source = Source::parse(file.to_str().unwrap()).unwrap();
            hashes.push(session.inspect(&source).await.unwrap().info_hash);
            session.add(&source, dir.path()).await.unwrap();
        }

        let claimed = std::collections::HashSet::from([hashes[2].clone()]);
        assert_eq!(session.forget_unclaimed(&claimed).await.unwrap(), 4);
        // And the one claimed is still the only one there.
        let nothing = std::collections::HashSet::new();
        assert_eq!(session.forget_unclaimed(&nothing).await.unwrap(), 1);
        session.stop().await;
    }

    #[tokio::test]
    async fn forgetting_a_torrent_leaves_its_files_alone() {
        // The same promise cancelling makes, for the same reason: these are
        // somebody's files, often sitting finished in their downloads
        // folder. This forgets bookkeeping and nothing else.
        let dir = tempfile::tempdir().unwrap();
        let torrent_file = torrent_of(dir.path(), "Finished.Long.Ago", "old.mkv", 20_000).await;
        let film = dir.path().join("Finished.Long.Ago").join("old.mkv");

        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(torrent_file.to_str().unwrap()).unwrap();
        session.add(&source, dir.path()).await.unwrap();

        session.forget_unclaimed(&std::collections::HashSet::new()).await.unwrap();

        assert!(film.exists(), "forgetting a torrent must not delete its files");
        assert_eq!(std::fs::metadata(&film).unwrap().len(), 20_000);
        session.stop().await;
    }

    #[tokio::test]
    async fn a_torrent_file_can_be_placed_without_asking_anybody() {
        // The other half of what the startup sweep needs. A paused torrent
        // records nothing until it is resumed, so the sweep asks the
        // address instead -- and a `.torrent` on disk *is* the metadata, so
        // reading it settles the question with no network at all. The
        // session here is offline, which is the proof.
        let dir = tempfile::tempdir().unwrap();
        let torrent_file = torrent_of(dir.path(), "Paused.Last.Week", "film.mkv", 20_000).await;
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(torrent_file.to_str().unwrap()).unwrap();

        let from_file = session.hash_of(&source).await.expect("a file should place itself");
        let from_listing = session.inspect(&source).await.unwrap().info_hash;
        assert_eq!(from_file, from_listing, "both routes must name the same torrent");

        // An http address of a `.torrent` would mean fetching it, which is
        // not worth a request at startup. The cost of declining is one
        // torrent kept that could have gone.
        let remote = Source::parse("https://example.invalid/a.torrent").unwrap();
        assert_eq!(session.hash_of(&remote).await, None);

        session.stop().await;
    }

    #[tokio::test]
    async fn a_listing_says_which_torrent_it_is() {
        // The hash is what ties a job in the database to a torrent in the
        // engine's own records, so it has to be the same spelling on both
        // sides: forty lowercase hex characters, as the engine names its
        // own files.
        let dir = tempfile::tempdir().unwrap();
        let torrent_file = torrent_of(dir.path(), "Some.Release", "film.mkv", 20_000).await;
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(torrent_file.to_str().unwrap()).unwrap();

        let hash = session.inspect(&source).await.unwrap().info_hash;
        assert_eq!(hash.len(), 40, "an info hash is twenty bytes in hex");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        session.stop().await;
    }

    /// Another torrent client on the same machine must not stop this one.
    ///
    /// 0.4.0 shipped with a fixed port and no second choice, so anything
    /// already holding it -- another client left running -- made the whole
    /// session fail to start, and with it every torrent.
    #[tokio::test]
    async fn a_port_already_in_use_falls_back_to_a_free_one() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();

        // Loopback only, with nothing announced: this must not reach out to
        // anybody, whatever it proves about ports.
        let quiet = |port: u16| SessionOptions {
            dht: None,
            disable_trackers: true,
            persistence: None,
            disable_local_service_discovery: true,
            listen: Some(librqbit::ListenerOptions {
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, port).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let session = open(dir.path().to_path_buf(), port, quiet).await.expect("should start");
        let got = session.listen_addr().expect("should be listening").port();
        assert_ne!(got, port, "somebody else has that one");
        assert_ne!(got, 0);
        session.stop().await;
    }

    /// Waits for a torrent to finish reading what is already on disk.
    async fn settled(torrent: &Torrent) -> Progress {
        for _ in 0..200 {
            let progress = torrent.progress();
            if progress.phase != Phase::Preparing {
                return progress;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("the torrent never finished checking");
    }

    /// A folder of two files with only the first on disk, and its torrent.
    async fn half_there(dir: &Path) -> PathBuf {
        let folder = dir.join("Two.Files");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.mkv"), vec![b'a'; 40_000]).unwrap();
        std::fs::write(folder.join("b.mkv"), vec![b'b'; 70_000]).unwrap();
        // Pieces small enough that neither file shares one with the other's
        // far end, so the files can be told apart by what is verified.
        let made = librqbit::create_torrent(
            &folder,
            librqbit::CreateTorrentOptions { piece_length: Some(16_384), ..Default::default() },
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let path = dir.join("Two.Files.torrent");
        std::fs::write(&path, made.as_bytes().unwrap()).unwrap();
        std::fs::remove_file(folder.join("b.mkv")).unwrap();
        path
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_file_reports_its_own_progress_and_the_choice_can_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = half_there(dir.path()).await;
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let listing = session.inspect(&Source::parse(file.to_str().unwrap()).unwrap()).await;
        let listing = listing.unwrap();
        let at = |name: &str| {
            listing.files.iter().find(|f| f.path.ends_with(name)).expect("listed").index
        };
        let (a, b) = (at("a.mkv"), at("b.mkv"));

        let output = dir.path().join("Two.Files");
        let torrent = session.start_listed(&listing, &output, None, no_limit()).await.unwrap();
        let before = settled(&torrent).await;
        assert_eq!(before.file_progress.len(), listing.files.len(), "one figure per file");
        assert!(before.file_progress[a] > before.file_progress[b], "{:?}", before.file_progress);
        assert_ne!(before.phase, Phase::Finished);
        assert_eq!(before.total, Some(110_000));

        // Leaving out the one that is missing makes the total smaller, which
        // is what the bar on screen is drawn against.
        torrent.choose(&[a]).await.unwrap();
        assert!(torrent.progress().total < Some(110_000));

        // And a number that names no file is refused rather than ignored.
        assert!(torrent.choose(&[99]).await.is_err());
        session.stop().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_held_paused_can_be_started_again_by_asking_for_it() {
        // What a restart leaves: librqbit has the torrent back, paused as it
        // was, and answers a request to add it with the one it holds. That
        // has to be resumable, or Resume after a restart does nothing.
        let dir = tempfile::tempdir().unwrap();
        let file = half_there(dir.path()).await;
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(file.to_str().unwrap()).unwrap();
        let listing = session.inspect(&source).await.unwrap();
        let output = dir.path().join("Two.Files");

        let first = session.start_listed(&listing, &output, None, no_limit()).await.unwrap();
        settled(&first).await;
        first.pause().await.unwrap();

        let again = session.start_listed(&listing, &output, None, no_limit()).await.unwrap();
        assert_eq!(again.progress().phase, Phase::Paused);
        again.resume().await.unwrap();
        assert_eq!(again.progress().phase, Phase::Running);
        session.stop().await;
    }

    #[tokio::test]
    async fn stopping_a_torrent_twice_is_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let file = torrent_of(dir.path(), "Done", "film.mkv", 20_000).await;
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let source = Source::parse(file.to_str().unwrap()).unwrap();
        let torrent = session.add(&source, &dir.path().join("Done")).await.unwrap();
        settled(&torrent).await;
        torrent.stop_seeding().await;
        torrent.stop_seeding().await;
        assert!(dir.path().join("Done/film.mkv").is_file());
        assert_eq!(session.forget_unclaimed(&Default::default()).await.unwrap(), 0, "it is gone");
        session.stop().await;
    }

    #[tokio::test]
    async fn a_folder_holding_one_file_is_still_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        let folder = torrent_of(dir.path(), "Some.Release", "film.mkv", 20_000).await;
        let source = Source::parse(folder.to_str().unwrap()).unwrap();
        assert!(!session.inspect(&source).await.unwrap().is_one_file());

        let film = dir.path().join("film.mkv");
        std::fs::write(&film, vec![b'x'; 20_000]).unwrap();
        let made = librqbit::create_torrent(
            &film,
            librqbit::CreateTorrentOptions::default(),
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let bare = dir.path().join("bare.torrent");
        std::fs::write(&bare, made.as_bytes().unwrap()).unwrap();
        let source = Source::parse(bare.to_str().unwrap()).unwrap();
        assert!(session.inspect(&source).await.unwrap().is_one_file());
        session.stop().await;
    }

    #[test]
    fn a_tracker_is_named_without_its_passkey() {
        let named = |address: &str| tracker_name(&url::Url::parse(address).unwrap());
        assert_eq!(
            named("https://tracker.example.org/abcdef0123456789/announce?uk=secret"),
            "https://tracker.example.org"
        );
        assert_eq!(
            named("udp://tracker.example.org:6969/announce"),
            "udp://tracker.example.org:6969"
        );
    }

    #[test]
    fn only_a_caller_from_outside_proves_the_port_is_reachable() {
        assert!(came_from_outside("203.0.113.9:51413"));
        assert!(came_from_outside("[::ffff:203.0.113.9]:51413"));
        assert!(came_from_outside("[2001:db8::1]:6881"));
        for nearby in
            ["192.168.1.20:6881", "[::ffff:10.0.0.4]:6881", "127.0.0.1:1", "[fe80::1]:1", "junk"]
        {
            assert!(!came_from_outside(nearby), "{nearby} never crossed the router");
        }
    }

    /// The guard on the test path itself.
    ///
    /// Every other test in this file builds an `offline` session, and the
    /// reason that is safe is that it opens nothing. Now that `start` does
    /// open a socket, joins a DHT and may ask the router to forward a port,
    /// the difference between the two is load-bearing: a day when `offline`
    /// quietly gained a listener is a day `cargo test` started announcing
    /// this machine to strangers. There is no matching unit test that
    /// `start` *does* listen, deliberately -- proving it would mean doing
    /// the thing this forbids. `tests/swarm.rs` checks that, and is ignored
    /// by default for the same reason.
    #[tokio::test]
    async fn an_offline_session_opens_no_socket() {
        let dir = tempfile::tempdir().unwrap();
        let session = Torrents::offline(dir.path(), dir.path().to_path_buf()).await.unwrap();
        assert_eq!(session.listening_on(), None, "a test must not listen for peers");
        session.stop().await;
    }

    #[test]
    fn a_tracker_must_be_a_tracker_address() {
        // The three schemes trackers actually speak. `udp` is the common
        // one, which is why this cannot defer to the http vetting the rest
        // of the app uses for mirrors.
        let good = vec![
            "udp://tracker.opentrackr.org:1337/announce".to_owned(),
            "https://tracker.example.invalid/announce".to_owned(),
            "http://tracker.example.invalid:6969/announce".to_owned(),
        ];
        assert_eq!(vet_trackers(&good).unwrap(), good);

        for bad in [
            "tracker.opentrackr.org:1337",
            "magnet:?xt=urn:btih:0000",
            "file:///etc/passwd",
            "ws://tracker.example.invalid",
        ] {
            assert!(
                vet_trackers(&[bad.to_owned()]).is_err(),
                "{bad} is not a tracker address and must be refused, not dropped"
            );
        }
    }

    #[test]
    fn blank_lines_in_the_tracker_box_are_not_a_refusal() {
        // It is a textarea. Somebody will leave a trailing newline, and
        // being told off for it would be absurd.
        let typed = vec![
            String::new(),
            "  udp://tracker.example.invalid:6969/announce  ".to_owned(),
            "   ".to_owned(),
        ];
        assert_eq!(vet_trackers(&typed).unwrap(), ["udp://tracker.example.invalid:6969/announce"]);
    }

    #[test]
    fn the_peer_id_carries_this_build_s_version() {
        // Not a fixed expectation: the point is that it tracks the
        // workspace version rather than a number somebody must remember to
        // bump, so the test reads the same source the code does.
        let (major, minor, patch, _) = version_quad();
        let expected: Vec<u8> = env!("CARGO_PKG_VERSION")
            .split(['.', '-', '+'])
            .take(3)
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        assert_eq!(vec![major, minor, patch], expected);
    }
}
