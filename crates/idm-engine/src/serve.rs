//! Serving mode: the engine behind the local IPC endpoint.
//!
//! This is what the browser extension ultimately talks to, by way of the
//! native messaging host, and what the desktop app will embed. The job
//! registry therefore lives here rather than in argument handling.
//!
//! # The destination is ours, not the caller's
//!
//! A request may suggest a filename; it can never name a directory. The
//! directory comes from this process's own configuration. That is the whole
//! reason the protocol has no path field: a request originating in a web page
//! should not get to choose where bytes land, and "sanitise the path" is a
//! weaker guarantee than having no path to sanitise.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::failure::Failure;
use crate::pairing::{PairingOutcome, PairingStore};
use idm_core::win::power::{ActionOutcome, ArmedAction, Canceller, PostAction, SystemPower};
use idm_ipc::protocol::{
    DownloadRequest, JobId, JobState, JobStatus, PostActionSetting, QueueView, Request, Response,
    Settings,
};
use idm_ipc::server::{ClientInfo, Handler};
use idm_ipc::{IpcServer, SessionToken};
use idm_net::download::{
    DownloadConfig, DownloadError, Progress, download_with_progress, filename_from_url,
    has_extension, sanitise_filename, says_what_it_is,
};
use idm_net::place::{RenameError, move_working_files, numbered};
use tokio::sync::Mutex;

struct JobRecord {
    status: JobStatus,
    abort: Option<tokio::task::AbortHandle>,
    /// The destination this job holds, released when it finishes.
    claimed: Option<PathBuf>,
    /// Everything needed to start this download, kept for the job's whole
    /// life rather than handed away when it starts.
    ///
    /// It used to be taken by the runner, which quietly made pausing
    /// one-way: the Cancel button set the state to Paused and kept the
    /// bytes, but Resume then refused with "that download cannot be
    /// resumed" because the config it needed had been moved out. Keeping it
    /// is what makes pause, reconnect and refresh-link all possible.
    ///
    /// Held in memory rather than rebuilt from the stored row because it
    /// carries the cookies the browser handed over, which are deliberately
    /// never written to the database and so could not be recovered from it.
    config: Box<DownloadConfig>,
    /// True while the job is queued and has not yet been handed a slot.
    waiting: bool,
    /// The named queue governing this job, if any.
    ///
    /// Held here as well as in the row because the scheduler reads it on
    /// every handover, and reaching the disk while holding the job lock is
    /// the one thing that loop must not do.
    queue: Option<i64>,
    /// Consecutive failures that looked like the network rather than the
    /// file. Drives how long to wait before trying again, and is cleared the
    /// moment anything succeeds.
    attempts: u32,
    /// When bytes last reached the disk, for the stall watchdog.
    last_progress: std::time::Instant,
    /// What it is busy with, for whatever is thinking of interrupting it.
    stage: Stage,
    /// Failed, read, and waved off the list.
    ///
    /// Hidden rather than removed, so asking for the same address again
    /// carries on with the bytes it has instead of starting a second copy.
    dismissed: bool,
    /// Stopped, waiting to be told which files of a torrent to fetch.
    ///
    /// Deliberately not a [`JobState`]: nothing has gone wrong and nothing
    /// has finished, and every exhaustive match over states would have to
    /// learn a word it has no other use for. It is a job that is running in
    /// every sense except that it is waiting on a person.
    picking: bool,
    /// When that wait runs out, so the window can count down to it.
    pick_by: Option<std::time::Instant>,
    /// Which files of a torrent were chosen, by index.
    ///
    /// `None` means nobody was ever asked, which is what makes the whole
    /// torrent the right answer. An empty list would mean somebody was
    /// asked and chose nothing, which is refused rather than stored.
    torrent_files: Option<Vec<usize>>,
    /// Where yt-dlp said it would put the video, once it has. Its unfinished
    /// parts are named after this.
    video_at: Option<PathBuf>,
    /// The finished file, once this download has made one of its own.
    ///
    /// Never one that was there before it, nor anything of a torrent's, so
    /// that cancelling may take it away.
    made: Option<PathBuf>,
    /// The browser's cookies let this in, and they are not here any more:
    /// they are never written down.
    signed_out: bool,
    /// A name and password were typed for this one download, and are not to
    /// be replaced by what is saved for the site.
    login_typed: bool,
}

/// What a job that has been handed a slot is spending its time on.
///
/// `Running` covers all of it, and to somebody reading the list that is the
/// right word. It is too coarse for the two things here that stop a download
/// on their own initiative, the stall watchdog and the schedule: silence
/// means a dead connection while bytes are being fetched, and means nothing
/// at all while a finished file is being scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Not started since this engine was.
    Idle,
    /// Bytes are expected, and this engine is what is waiting for them.
    Fetching,
    /// Bytes come through something that keeps its own time: a swarm, a
    /// stream's segments, yt-dlp. Each goes quiet for good reasons -- no
    /// peers yet, joining sound to picture -- and gives up on its own terms.
    Supervised,
    /// Every byte is here and the file is being scanned, unpacked or handed
    /// to the person's own program.
    Finishing,
}

impl Stage {
    /// Where a download of this address begins.
    ///
    /// The same tests, in the same order, that `start` dispatches on, so the
    /// two cannot disagree about what an address is.
    fn of(url: &str) -> Self {
        if idm_torrent::Source::parse(url).is_some() || idm_net::stream::looks_like_manifest(url) {
            Self::Supervised
        } else {
            Self::Fetching
        }
    }
}

impl JobRecord {
    /// Whether this is one of the few that may run at a time.
    ///
    /// Not one waiting on a person, which uses no connection, and would stall
    /// everything behind it while somebody reads a list of files. Nor a
    /// torrent that nobody has anything to give for: three magnet links whose
    /// people have all gone home used to be the end of every other download.
    fn holds_a_slot(&self) -> bool {
        !self.waiting
            && !self.picking
            && matches!(self.status.state, JobState::Queued | JobState::Running)
            && !self.is_a_lonely_torrent()
    }

    fn is_a_lonely_torrent(&self) -> bool {
        self.last_progress.elapsed() > LONELY_TORRENT
            && self.stage == Stage::Supervised
            && matches!(self.status.state, JobState::Queued | JobState::Running)
            && idm_torrent::Source::parse(&self.config.url).is_some()
    }

    /// Whether "Pause all" has anything to stop here.
    ///
    /// Not one whose bytes are all here: it is using no connection, and
    /// stopping it halfway through a scan or an unpack would have the scan
    /// done again. Nor one waiting to hear whether it is wanted at all.
    fn can_be_held(&self) -> bool {
        self.status.already.is_none()
            && match self.status.state {
                JobState::Running => self.stage != Stage::Finishing,
                JobState::Queued | JobState::Reconnecting => true,
                _ => false,
            }
    }

    /// Whether every byte is here and only the looking over is left.
    fn is_finishing(&self) -> bool {
        self.status.state == JobState::Running && self.stage == Stage::Finishing
    }

    /// Whether this one may be given another name.
    ///
    /// Only what this engine writes under a name of its own choosing. A
    /// torrent's files are named by the torrent. A stream and a video are put
    /// together from parts named after the whole, by something that would
    /// start again if it could not find them.
    fn can_be_renamed(&self) -> bool {
        self.status.already.is_none()
            && self.video_at.is_none()
            && !matches!(self.status.state, JobState::Completed | JobState::Cancelled)
            && !matches!(self.stage, Stage::Supervised | Stage::Finishing)
            && Stage::of(&self.config.url) == Stage::Fetching
    }

    /// Stops it where it is, until somebody says otherwise.
    fn hold(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.status.state = JobState::Paused;
        self.status.bytes_per_sec = 0.0;
        self.status.connections = 0;
        self.status.retry_in_secs = None;
        self.status.error = None;
        self.status.error_kind = None;
        // Stopped by hand, so it is not waiting for a slot; it waits for the
        // user instead.
        self.waiting = false;
        self.attempts = 0;
        stop_asking(self);
    }

    /// Takes down why the last attempt stopped, once this one has more to
    /// show for itself.
    ///
    /// Not when the attempt starts: until something arrives, "could not reach
    /// the server" is still the best answer to why nothing is moving. After
    /// that it is an error under a download that is plainly going.
    fn moved_to(&mut self, downloaded: u64) {
        if downloaded > self.status.downloaded {
            self.status.error = None;
            self.status.error_kind = None;
        }
        self.status.downloaded = downloaded;
    }

    /// As [`Self::moved_to`], for a transfer that carries on from where it
    /// stopped, so that more bytes mean the connection is back.
    ///
    /// Without that a download that drops once an hour on a long transfer
    /// would creep up to the longest backoff and stay there. A stream or a
    /// video begins again instead, and gets as far as it did last time every
    /// time; that must not count as having recovered.
    fn carried_on_to(&mut self, downloaded: u64) {
        if downloaded > self.status.downloaded {
            self.attempts = 0;
            self.last_progress = std::time::Instant::now();
        }
        self.moved_to(downloaded);
    }

    /// Puts it back in line for a slot, as if it had never stopped.
    fn go_on(&mut self) {
        // Asking for it by hand clears the backoff: the user plainly believes
        // the connection is back, and making them wait out a timer they
        // cannot see would be rude.
        self.attempts = 0;
        self.status.retry_in_secs = None;
        self.status.state = JobState::Queued;
        self.status.error = None;
        self.status.error_kind = None;
        // A fresh attempt vets the extra addresses again, so whatever it
        // decided last time is not evidence now.
        self.status.note = None;
        self.status.already = None;
        self.waiting = true;
        self.dismissed = false;
        self.made = None;
    }

    /// Whether this is a reason for the machine not to go to sleep.
    ///
    /// Something under way, that is, and getting somewhere. A torrent nobody
    /// has and a link to a server that is gone would each keep a machine up
    /// for as long as it was left, and on battery that is until it was flat.
    /// Seeding does not count, nor does a question waiting on a person: they
    /// go on for as long as nobody comes back.
    fn keeps_awake(&self) -> bool {
        match self.status.state {
            JobState::Running if self.picking => false,
            // Scanning, unpacking, or somebody's own program.
            JobState::Running if self.stage == Stage::Finishing => true,
            JobState::Running if idm_torrent::Source::parse(&self.config.url).is_some() => {
                self.last_progress.elapsed() < QUIET_TORRENT
            }
            // Everything else gives up on silence by itself, and what counts
            // is how often it has. The moments between one attempt and the
            // next are part of trying.
            JobState::Running | JobState::Reconnecting | JobState::Queued => {
                !self.waiting && self.attempts <= VAIN_ATTEMPTS
            }
            _ => false,
        }
    }
}

/// How long a torrent may go without a byte before the machine may sleep.
///
/// Long, because one that is slow to find anybody is ordinary, and because
/// checking what is already on disk shows no progress until it is done.
const QUIET_TORRENT: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// How long a torrent may go without a byte before others start beside it.
const LONELY_TORRENT: std::time::Duration = std::time::Duration::from_secs(60);

/// How many attempts in a row may come to nothing before the machine may
/// sleep. At fifteen seconds between them, five minutes at the very least,
/// which is longer than a router takes to restart.
const VAIN_ATTEMPTS: u32 = 20;

/// Takes back a question that nobody is waiting for the answer to.
fn stop_asking(job: &mut JobRecord) {
    job.picking = false;
    job.pick_by = None;
    if let Some(view) = job.status.torrent.as_mut() {
        view.choosing = false;
    }
}

/// One file of a torrent being fetched from the front.
///
/// Stops with its owner: dropping this is how it is called off, so taking it
/// out of the map is the whole of what any caller has to remember.
struct InOrder {
    file: usize,
    task: tokio::task::AbortHandle,
}

impl Drop for InOrder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Lets requests about the same thing through one at a time.
///
/// Between finding that nothing is fetching an address and putting it on the
/// list, the server is asked for a name and a proxy script may be run, and
/// that can take seconds. A second press in between found nothing either, and
/// the same file was fetched twice, side by side.
#[derive(Default)]
struct Turnstile(std::sync::Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>);

impl Turnstile {
    /// Waits for whoever is through before. Over when the answer is dropped.
    async fn enter(&self, about: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            turns.retain(|_, turn| turn.strong_count() > 0);
            let turn = turns.get(about).and_then(std::sync::Weak::upgrade).unwrap_or_default();
            turns.insert(about.to_owned(), Arc::downgrade(&turn));
            turn
        };
        turn.lock_owned().await
    }
}

/// How many torrents may fetch a file from the front at once.
///
/// Each one holds a place in the small pool librqbit checks and writes
/// pieces with, for as long as it runs. Filling that pool with readers
/// waiting for pieces would leave nothing to write the pieces they are
/// waiting for.
const MAX_IN_ORDER: usize = 3;

/// Shared engine state.
///
/// Held behind an `Arc` inside [`Engine`] so that `handle(&self)` can give a
/// clone to a spawned download task. The alternative — recovering an
/// `Arc<Self>` from `&self` — is only sound while every caller happens to hold
/// one, which is not a property the type can enforce.
struct Inner {
    output_dir: PathBuf,
    max_connections: u32,
    next_id: AtomicU64,
    jobs: Mutex<HashMap<JobId, JobRecord>>,
    settings: Mutex<Settings>,
    settings_file: PathBuf,
    /// Durable state. Optional: the engine runs without it, and everything
    /// it holds is a convenience rather than something a download needs.
    store: Option<Arc<idm_store::Store>>,
    /// Maps a live job to its row, so progress reaches the right one.
    rows: Mutex<HashMap<JobId, i64>>,
    /// One speed limit for every download the engine runs.
    limiter: Arc<idm_net::limiter::RateLimiter>,
    /// One limiter per queue, each sitting inside the shared one above.
    ///
    /// Shared by everything that queue is running, which is what makes it a
    /// limit on the queue rather than on each of its downloads: five
    /// downloads from a queue held to 1 MB/s come to 1 MB/s, not five.
    ///
    /// Retuned in place rather than replaced, because a running download
    /// holds this very `Arc` as its limiter's parent -- which is also why a
    /// download moved into a different queue while it is running stays
    /// under the old queue's limit until it next starts. Making the link
    /// swappable would put a lock in the path every chunk of every download
    /// takes, to serve the rarest way of using this.
    queue_limiters: Mutex<HashMap<i64, Arc<idm_net::limiter::RateLimiter>>>,
    /// Destinations a running download has claimed.
    ///
    /// Two downloads that derive the same name — `setup.exe` from two
    /// different sites, or a batch whose URLs differ only in a query
    /// parameter — would otherwise write the same part file and fight over
    /// the rename at the end. One wins, one fails, and which is luck.
    /// Checked against the disk as well, so an existing file is not
    /// overwritten either.
    claimed: Mutex<std::collections::HashSet<PathBuf>>,
    /// What is being asked for and is not on the list yet.
    arriving: Turnstile,
    pairings: Mutex<PairingStore>,
    /// The post-download action counting down, if one is.
    ///
    /// More than the canceller, because the window has to be able to say
    /// *what* is about to happen and *when*: a bare "something is armed"
    /// is not something anyone can act on, and for three of the four
    /// actions the thing about to happen is the machine going away.
    armed: Mutex<Option<Armed>>,
    /// The BitTorrent session, while anything needs one.
    ///
    /// Lazy on purpose. A session listens on a port, joins the DHT and
    /// announces itself; somebody who never opens a torrent should have this
    /// app doing none of that. One for the whole engine, not one per job:
    /// see `idm_torrent::Torrents`. And put away again once the last
    /// torrent is done — see `stop_torrents_when_idle` — because the same
    /// person should not have the app in the DHT for the rest of the day
    /// over one torrent this morning.
    torrents: Mutex<Option<Arc<idm_torrent::Torrents>>>,
    /// How many `run_torrent` tasks are alive right now.
    ///
    /// `live_torrents` cannot answer this: a magnet spends its first
    /// minutes looking up metadata before it has an entry there, and the
    /// session must not be torn down under it. Counted by a guard, so a
    /// pause or cancel that aborts the task still counts back down.
    torrent_users: AtomicUsize,
    /// The named queues, mirrored from the store.
    ///
    /// A mirror rather than a lookup: `pump` consults this while holding the
    /// job registry, and a SQLite read under that lock would put the disk on
    /// the path of every single handover. The store stays the durable copy
    /// and this is reloaded from it whenever a queue changes.
    queues: Mutex<Vec<crate::queues::Queue>>,
    /// The bandwidth rules, mirrored from the store.
    ///
    /// A mirror for the same reason the queues are one: `pump` consults it
    /// while holding the job registry, and reaching SQLite under that lock
    /// would put the disk on the path of every handover between downloads.
    rules: Mutex<Vec<crate::schedule::Rule>>,
    /// Wakes the schedule's task when the rules are not what it went to sleep
    /// on.
    rules_changed: tokio::sync::Notify,
    /// What the schedule last decided.
    ///
    /// Kept rather than recomputed because `pump` consults it on every
    /// handover, and reading the clock and walking the rules there would
    /// put both on the path of starting every download.
    in_force: Mutex<crate::schedule::Action>,
    /// The fastest everything together has gone since there was last nothing
    /// to do.
    top_speed: Mutex<TopSpeed>,
    /// What has been used of the data allowance, and when downloads may go on
    /// if it was all of it.
    allowance: Mutex<crate::allowance::Allowance>,
    spent_until: Mutex<Option<u64>>,
    /// The playlists and channels looked at for new videos.
    follows: Mutex<Vec<crate::follows::Follow>>,
    /// Rung for one that has never been looked at.
    follow_added: tokio::sync::Notify,
    /// Where saved passwords live.
    ///
    /// Behind a trait so the tests can prove the refusals without writing
    /// to the machine's real Credential Manager, and without leaving
    /// entries behind in somebody's Control Panel.
    vault: Arc<dyn idm_core::win::credentials::Vault>,
    /// Rung every time settings are saved.
    ///
    /// A watch channel rather than a `Notify` so a waiter that was busy
    /// when the save happened still sees it: the channel keeps a version,
    /// and `changed()` returns at once for anything not yet seen. The web
    /// and RPC supervisors sleep on this instead of polling the settings
    /// every few seconds for a switch that flips a few times a year.
    settings_saved: tokio::sync::watch::Sender<()>,
    /// The torrents currently in that session, by job.
    ///
    /// Needed because cancelling aborts the job's task, and a torrent is not
    /// the task -- it lives in the session and would keep running, and keep
    /// talking to peers, with nothing left watching it.
    live_torrents: Mutex<HashMap<JobId, Arc<idm_torrent::Torrent>>>,
    /// Where an answer to "which files?" is posted, for the job waiting on it.
    pickers: Mutex<HashMap<JobId, tokio::sync::oneshot::Sender<Vec<usize>>>>,
    /// Torrents still giving their bytes away, and the task watching each.
    ///
    /// Not `JobRecord::abort`, which `finish` clears the moment a download
    /// completes -- and completing is exactly when seeding starts.
    seeders: Mutex<HashMap<JobId, tokio::task::AbortHandle>>,
    /// Torrents fetching one file from the front, and the task doing it.
    readers: Mutex<HashMap<JobId, InOrder>>,
}

/// Runs downloads on behalf of IPC clients.
pub struct Engine {
    inner: Arc<Inner>,
}

/// What [`Engine::restore_interrupted`] brought back.
#[derive(Debug, Default)]
pub struct Restored {
    /// Every download now on the list that was there before, so that whoever
    /// announces new ones can tell these are not.
    pub ids: Vec<JobId>,
    /// How many of them are still to be finished; the rest had failed.
    pub unfinished: usize,
}

impl Engine {
    /// Opens the store and starts the engine, its background tasks included.
    ///
    /// `runtime` is where those tasks live: the stall watchdog, the writer
    /// that records progress, and the bandwidth schedule. It is asked for
    /// rather than looked up because looking it up failed silently for as
    /// long as the app has existed. The app builds its engine in `main`,
    /// before Tauri's runtime is the current one, so all three found nothing
    /// to run on and quietly did not start -- while `idm --serve`, which is
    /// where they were tried, had them all along. An argument cannot be
    /// forgotten that way.
    pub fn new(
        output_dir: PathBuf,
        max_connections: u32,
        runtime: &tokio::runtime::Handle,
    ) -> Arc<Self> {
        let store = crate::open_store();
        if let Some(store) = &store {
            // Anything still marked running belongs to an engine that is no
            // longer there. Left alone it would show the user a download
            // that looks live and will never move again.
            if let Err(error) = store.requeue_interrupted() {
                tracing::warn!(%error, "could not tidy interrupted downloads");
            }
        }
        let _on = runtime.enter();
        Self::with_parts(output_dir, max_connections, settings_path(), store)
    }

    /// Folds the database's write-ahead log back into the file itself.
    ///
    /// For callers on their way out. Nothing closes this connection -- a
    /// Tauri `exit` and a `process::exit` both skip every destructor -- so
    /// without this the newest rows stay in the log and `state.sqlite3`
    /// alone, which is what a backup takes, keeps what it last folded back.
    ///
    /// Reported rather than returned: the caller is already leaving, and
    /// there is nothing it could usefully do about a failure.
    pub fn checkpoint(&self) {
        if let Some(store) = &self.inner.store
            && let Err(error) = store.checkpoint()
        {
            tracing::warn!(%error, "could not fold the database log back on the way out");
        }
    }

    /// An engine with no store, pointed at a chosen settings file.
    /// Tests only: real use goes through `new`, which opens the store.
    #[cfg(test)]
    pub fn with_settings_file(
        output_dir: PathBuf,
        max_connections: u32,
        settings_file: PathBuf,
    ) -> Arc<Self> {
        Self::with_parts(output_dir, max_connections, settings_file, None)
    }

    fn with_parts(
        output_dir: PathBuf,
        max_connections: u32,
        settings_file: PathBuf,
        store: Option<Arc<idm_store::Store>>,
    ) -> Arc<Self> {
        let starting_limit = load_settings(&settings_file).speed_limit_bytes_per_sec;
        // Read once, here, rather than on demand. Without this the first
        // handover after a restart would find no queues and start everything
        // a queue was meant to hold back.
        let rows = store.as_deref().map(read_queues).unwrap_or_default();
        let queues = for_scheduling(&rows);
        // Built before `Inner`, because each one needs the shared limiter as
        // its parent and that has to exist first.
        let limiter = Arc::new(idm_net::limiter::RateLimiter::new(starting_limit));
        let queue_limiters = rows
            .iter()
            .map(|queue| {
                let within =
                    idm_net::limiter::RateLimiter::within(queue.speed_limit, Arc::clone(&limiter));
                (queue.id, Arc::new(within))
            })
            .collect();
        // Read here too, and for the same reason: without it the first
        // handover after a restart would find no rules and start downloads
        // a schedule was meant to be holding back.
        let rules = store.as_deref().map(read_rules).unwrap_or_default();
        let engine = Arc::new(Self {
            inner: Arc::new(Inner {
                output_dir,
                max_connections,
                next_id: AtomicU64::new(1),
                jobs: Mutex::new(HashMap::new()),
                settings: Mutex::new(load_settings(&settings_file)),
                pairings: Mutex::new(PairingStore::load(
                    settings_file.with_file_name("pairings.json"),
                )),
                allowance: Mutex::new(crate::allowance::Allowance::load(
                    &settings_file.with_file_name("allowance.json"),
                )),
                spent_until: Mutex::new(None),
                follows: Mutex::new(crate::follows::load(
                    &settings_file.with_file_name("follows.json"),
                )),
                follow_added: tokio::sync::Notify::new(),
                settings_file,
                store,
                rows: Mutex::new(HashMap::new()),
                limiter,
                queue_limiters: Mutex::new(queue_limiters),
                claimed: Mutex::new(std::collections::HashSet::new()),
                arriving: Turnstile::default(),
                armed: Mutex::new(None),
                torrents: Mutex::new(None),
                torrent_users: AtomicUsize::new(0),
                live_torrents: Mutex::new(HashMap::new()),
                pickers: Mutex::new(HashMap::new()),
                seeders: Mutex::new(HashMap::new()),
                readers: Mutex::new(HashMap::new()),
                queues: Mutex::new(queues),
                rules: Mutex::new(rules),
                rules_changed: tokio::sync::Notify::new(),
                // Whatever the settings say until the schedule task has
                // had its first look, which is the behaviour from before
                // schedules existed.
                in_force: Mutex::new(crate::schedule::Action::Limit(starting_limit)),
                top_speed: Mutex::default(),
                vault: Arc::new(idm_core::win::credentials::WindowsVault),
                settings_saved: tokio::sync::watch::Sender::new(()),
            }),
        });
        start_stall_watchdog(Arc::clone(&engine.inner));
        start_progress_writer(Arc::clone(&engine.inner));
        start_bandwidth_schedule(Arc::clone(&engine.inner));
        start_counting_data(Arc::clone(&engine.inner));
        start_following(Arc::clone(&engine.inner));
        start_staying_awake(Arc::clone(&engine.inner));
        engine
    }

    /// Decides whether to accept a request, and under what filename.
    ///
    /// Returns a sanitised *leaf* name. The caller joins it to our output
    /// directory; nothing from the request contributes a path component.
    fn vet(
        &self,
        request: &DownloadRequest,
        min_takeover_bytes: u64,
        file_transfer: bool,
    ) -> Result<String, String> {
        request.validate_with(file_transfer)?;

        // The threshold is about whether a download is big enough to be
        // worth taking over. A stream manifest is a few hundred bytes and
        // stands for a video of gigabytes, so its own size says nothing —
        // measuring it would refuse every stream there is. A `.torrent` is
        // the same trick in a different wrapper: thirty kilobytes of bencode
        // standing for however large the swarm's files are.
        let manifest = idm_net::stream::looks_like_manifest(&request.url);
        let torrent = idm_torrent::Source::parse(&request.url);
        if let Some(size) = request.size_hint
            && !manifest
            && torrent.is_none()
            && size < min_takeover_bytes
        {
            return Err(format!(
                "{size} bytes is below the {min_takeover_bytes} byte takeover threshold"
            ));
        }

        // A torrent names itself. Taking the leaf of the address would give
        // `download.bin` for every magnet there is, since a magnet has no
        // path to take a leaf from.
        if let Some(source) = &torrent {
            let name = request
                .filename
                .as_deref()
                .and_then(sanitise_filename)
                .or_else(|| sanitise_filename(&source.provisional_name()))
                .unwrap_or_else(|| "torrent".to_owned());
            return Ok(name);
        }

        // A suggested name goes through the same sanitiser as a
        // Content-Disposition header, because both are untrusted input.
        let given = request.filename.as_deref().and_then(sanitise_filename);

        // A stream is named for the video and not for its playlist. The name
        // is what is reserved, sorted by, scanned and opened afterwards, and
        // no file called `master.m3u8` is ever written: they all looked for
        // something that was not there.
        if manifest {
            return Ok(idm_net::stream::output_name(&request.url, given.as_deref()));
        }
        Ok(given.unwrap_or_else(|| name_from_url(&request.url)))
    }

    /// Queues a request, expanding a `[1-100]` range into one job each.
    ///
    /// Wrapped around `enqueue` rather than folded into it so that a single
    /// download takes exactly the path it always did — the common case does
    /// not go through list handling it has no use for.
    ///
    /// The reply names the first job, because a caller with one id can ask
    /// about it; naming none would leave a browser extension unable to tell
    /// a queued batch from a refused one.
    async fn enqueue_batch(&self, client: &ClientInfo, request: DownloadRequest) -> Response {
        // Only for somebody who typed it. A page's own link can have brackets
        // in it, `Series [01-12].zip`, and was fetched as twelve files that do
        // not exist. The same goes for one being downloaded a second time.
        if !client.is_trusted() || request.again || !crate::batch::is_pattern(&request.url) {
            return self.enqueue(client, request).await;
        }

        let urls = match crate::batch::expand(&request.url) {
            Ok(urls) => urls,
            Err(error) => return Response::Rejected { reason: error.to_string() },
        };

        let mut first = None;
        let mut accepted = 0usize;
        let mut refused: Option<String> = None;

        for url in urls {
            // The suggested name belongs to one file, so it cannot be
            // reused across a series; each URL names its own.
            let one = DownloadRequest { url, filename: None, ..request.clone() };
            match self.enqueue(client, one).await {
                Response::Accepted { id } => {
                    accepted += 1;
                    first.get_or_insert(id);
                }
                Response::Rejected { reason } => refused = Some(reason),
                other => return other,
            }
        }

        match first {
            // Partial failure is reported as success with a note in the log
            // rather than as a refusal: the downloads that were accepted are
            // running, and calling that a failure would be wrong.
            Some(id) => {
                if let Some(reason) = refused {
                    tracing::warn!(accepted, %reason, "some of the batch was refused");
                }
                tracing::info!(accepted, "queued a batch");
                Response::Accepted { id }
            }
            None => Response::Rejected {
                reason: refused.unwrap_or_else(|| "nothing in that range could be queued".into()),
            },
        }
    }

    /// Reserves a destination, adding a counter if it is taken.
    ///
    /// Checks the claims of other running downloads and the disk together,
    /// under one lock: checking only the disk would let two downloads
    /// enqueued moments apart both find the name free, and checking only
    /// the claims would overwrite a file already there. The part file is
    /// checked too, because an interrupted download holds a name it means
    /// to finish using.
    async fn claim_destination(&self, dir: &std::path::Path, filename: &str) -> (String, PathBuf) {
        claim_destination(&self.inner, dir, filename).await
    }

    async fn enqueue(&self, client: &ClientInfo, mut request: DownloadRequest) -> Response {
        // The answer to a question put to a person, so not a page's to give.
        request.again &= client.is_trusted();
        let settings = self.inner.settings.lock().await.clone();

        // The kill switch, enforced here rather than in the extension. An
        // extension-only switch is cosmetic: anything already holding the
        // token could still queue downloads.
        if client.is_browser() {
            if !settings.browser_integration {
                return Response::Rejected {
                    reason: "browser integration is switched off in DivinePulse".into(),
                };
            }
            // Approved by a human, in the app, before anything is queued.
            let paired = match &client.client_id {
                Some(id) => self.inner.pairings.lock().await.is_paired(id),
                None => false,
            };
            if !paired {
                return Response::Rejected {
                    reason: "this extension is not paired; approve it in DivinePulse".into(),
                };
            }
            // Enforced here, not in the extension, for the same reason as the
            // kill switch above: a switch only the extension honours is
            // cosmetic to anything holding the token.
            let enabled = match &client.client_id {
                Some(id) => self.inner.pairings.lock().await.is_enabled(id),
                None => false,
            };
            if !enabled {
                return Response::Rejected {
                    reason: "this browser is switched off in DivinePulse".into(),
                };
            }
        }

        // Only the app and the command line may name an ftp or sftp
        // address. A page handing one over would put credentials in a URL
        // and reach servers the browser itself could not.
        let filename = match self.vet(&request, settings.min_takeover_bytes, client.is_trusted()) {
            Ok(name) => name,
            Err(reason) => return Response::Rejected { reason },
        };

        // Settled once, because three later decisions turn on it and
        // re-parsing in each place is how they come to disagree.
        let torrent = idm_torrent::Source::parse(&request.url);

        // Held until this one is on the list, where a second asking finds it.
        let turn = self.inner.arriving.enter(&request.url).await;

        // A name the URL cannot supply is asked of the server before anything
        // is decided. See `name_from_server`. Never for a torrent: there is
        // no server to ask, and a magnet would be sent as an HTTP address.
        // The real name comes from the metadata, once the swarm supplies it.
        let filename = if torrent.is_none()
            && request.filename.is_none()
            && !idm_net::stream::looks_like_manifest(&request.url)
            && !names_a_file(&request.url)
        {
            // The proxy goes with it: this is a real request to the origin,
            // and a network where downloads must be proxied is one where
            // this probe would otherwise hang until its timeout and then
            // silently fall back to guessing from the URL.
            let proxy =
                crate::proxy::mode_for(&self.inner.settings.lock().await.clone(), &request.url)
                    .await;
            name_from_server(&request, proxy).await.unwrap_or(filename)
        } else {
            filename
        };

        // Asking for something already here continues it rather than
        // starting a second copy beside it. Without this, downloading the
        // same file again -- the obvious thing to do when one stopped --
        // produced "file (1)" next to a half-finished "file", and the work
        // already done was abandoned rather than used.
        let existing = self.unfinished_job_for(&request.url).await;
        if let Some((id, true)) = existing {
            return self.asked_again(id, &request).await;
        }

        // Checked against the queues that exist, not taken on trust. An id
        // naming nothing would otherwise be kept on the job and read as "no
        // queue" by the scheduler, which starts the download immediately --
        // the opposite of what asking for a queue meant.
        let queue = match request.queue {
            Some(wanted) => {
                let queues = self.inner.queues.lock().await;
                if crate::queues::find(&queues, wanted).is_none() {
                    return Response::Rejected { reason: "that queue no longer exists".into() };
                }
                Some(wanted)
            }
            None => None,
        };

        let id = JobId(self.inner.next_id.fetch_add(1, Ordering::SeqCst));

        // Decided before the download starts, because the destination has
        // to be settled before the first byte is written — there is no
        // moving the file afterwards without racing whatever opened it.
        // Not for a torrent: there is nothing yet to sort by. Its name is an
        // info hash, or a folder name with no extension, and what it
        // actually contains is known only once the metadata arrives. That
        // happens in `run_torrent`, which places it before writing anything
        // -- which is all the rule here ever required.
        let category = (torrent.is_none() && settings.sort_into_folders)
            .then(|| crate::category::category_for(&filename))
            .flatten();
        // The chosen folder if there is one, else the default the engine was
        // started with. Read now, so a change applies to what is queued next
        // and never moves a download already under way.
        let base_dir = match folder_to_use(&self.inner, &settings) {
            Ok(folder) => folder,
            Err(reason) => return Response::Rejected { reason },
        };
        let output_dir = match category {
            Some(category) => base_dir.join(category),
            None => base_dir.clone(),
        };

        let (already, size) = if asks_before_another(client) && !request.again {
            let folders = vec![output_dir.clone(), base_dir, self.inner.output_dir.clone()];
            self.already_have(&request, &filename, torrent.as_ref(), folders).await
        } else {
            (None, request.size_hint)
        };
        // One given up on is picked up again only now: having the file is the
        // better reason not to have been fetching it.
        if already.is_none()
            && let Some((id, _)) = existing
        {
            return self.asked_again(id, &request).await;
        }

        // Settled before anything is written, and held until the job ends.
        //
        // Not for a torrent. A claim reserves one file path and sidesteps a
        // collision by downloading to `name (1)`; a torrent writes a whole
        // folder of files whose names come from the metadata, and librqbit
        // places them itself. Reserving a path here would reserve one nothing
        // is ever written to.
        let (filename, claimed_path) = if torrent.is_some() {
            (filename, None)
        } else {
            let (filename, claimed) = self.claim_destination(&output_dir, &filename).await;
            (filename, Some(claimed))
        };

        let mut config = DownloadConfig::new(request.url.clone(), output_dir.clone());
        config.filename = Some(filename.clone());
        config.conn.per_host_max = self.inner.max_connections;
        config.referrer = request.referrer.clone();
        config.cookies = request.cookies.clone();
        says_who(&mut config, request.user_agent.as_deref());
        config.mirrors = request.mirrors.clone();
        config.expected = request.offered.then(|| idm_net::download::Expected {
            size: request.size_hint,
            // One that did not say what it was may have been anything.
            page: request.mime.as_deref().is_none_or(|kind| kind.contains("html")),
        });
        // Nested, never swapped in: a cap on one download must not let it
        // out of its queue's, nor either of them out of the shared ceiling.
        // See `RateLimiter::within`.
        config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::within(
            0,
            queue_limiter(&self.inner, queue).await,
        )));
        config.http.proxy =
            crate::proxy::mode_for(&self.inner.settings.lock().await.clone(), &config.url).await;
        // A name without a password is somebody halfway through typing, and
        // sending it alone would ask the server to refuse an empty secret.
        let typed = request
            .username
            .clone()
            .zip(request.password.clone())
            .filter(|(name, _)| !name.is_empty());
        let login_typed = typed.is_some();
        self.attach_credential(&mut config, typed).await;
        config.profiles =
            self.inner.store.clone().map(|store| store as Arc<dyn idm_core::sched::ProfileStore>);

        // Recorded before the download starts, so a crash one second in
        // still leaves a row saying what was being fetched. Cookies are not
        // among the fields: see the store's own documentation.
        if let Some(store) = &self.inner.store {
            let row = idm_store::NewJob {
                url: request.url.clone(),
                filename: filename.clone(),
                output_dir: output_dir.display().to_string(),
                total: size,
                referrer: request.referrer.clone(),
                user_agent: request.user_agent.clone(),
                mime: request.mime.clone(),
                category: category.map(str::to_owned),
                // Not the cookies themselves — only that there were some,
                // so a later restart knows this one cannot just be retried.
                needs_browser_auth: request.cookies.is_some(),
                // Kept so that pausing and resuming does not quietly turn a
                // multi-source download into a single-source one.
                mirrors: request.mirrors.clone(),
                ..Default::default()
            };
            match store.add_job(&row) {
                Ok(row_id) => {
                    self.inner.rows.lock().await.insert(id, row_id);
                    // So a restart finds it in the same queue. Written after
                    // the row exists rather than as a column on it, because
                    // the assignment also sets the job's position within the
                    // queue, which is the store's business to work out.
                    if let Some(queue) = queue
                        && let Err(error) = store.assign_to_queue(row_id, Some(queue))
                    {
                        tracing::warn!(%error, "could not put the job in its queue");
                    }
                }
                Err(error) => tracing::warn!(%error, "could not record the job"),
            }
        }

        let status = JobStatus {
            id,
            url: request.url.clone(),
            filename,
            output_dir: output_dir.display().to_string(),
            // Until somebody says they want another.
            state: if already.is_some() { JobState::Paused } else { JobState::Queued },
            downloaded: 0,
            total: already.as_ref().and(size),
            bytes_per_sec: 0.0,
            connections: 0,
            error: None,
            retry_in_secs: None,
            note: None,
            error_kind: None,
            queue,
            speed_limit: 0,
            // Settled as it joins the list; see `next_position`.
            position: 0,
            // Nothing torrent-shaped is known at this point; `record_torrent`
            // fills it in once the swarm says something.
            torrent: None,
            // Filled in by `status`, from the queue table as it stands when
            // the window asks.
            queue_name: None,
            already: already.clone(),
            can_rename: false,
        };

        self.join_the_list(
            id,
            JobRecord {
                status,
                abort: None,
                claimed: claimed_path,
                config: Box::new(config),
                waiting: already.is_none(),
                queue,
                attempts: 0,
                last_progress: std::time::Instant::now(),
                stage: Stage::Idle,
                dismissed: false,
                picking: false,
                pick_by: None,
                torrent_files: None,
                video_at: None,
                made: None,
                signed_out: false,
                login_typed,
            },
        )
        .await;
        drop(turn);
        if let Some(have) = &already {
            // Marked as well as paused, so that a restart asks again rather
            // than showing a download that stopped for no stated reason.
            let outcome = idm_store::Outcome {
                kind: crate::already::CODE,
                summary: "Already downloaded",
                detail: &have.path,
            };
            write_state(&self.inner, id, JobState::Paused, Some(outcome)).await;
        }
        pump(Arc::clone(&self.inner)).await;
        if request.offered
            && let Some(reason) = self.is_not_to_be_had(id).await
        {
            self.forget_job(id).await;
            return Response::Rejected { reason };
        }
        Response::Accepted { id }
    }

    /// Why a download the browser offered is better left with it, once the
    /// server has been asked for it.
    ///
    /// The browser cancels its own as soon as it is told this one was taken,
    /// and what it was getting may not be had by asking again: the answer to
    /// a form, a file behind a sign-in, a link that was good for one visit.
    /// It was cancelled first, and there was then nothing at all.
    ///
    /// Nothing is said about one that is waiting for a slot, or for a server
    /// that is slow or busy. Those are taken, and carry on as they always did.
    async fn is_not_to_be_had(&self, id: JobId) -> Option<String> {
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(4);
        let until = std::time::Instant::now() + PATIENCE;
        while std::time::Instant::now() < until {
            {
                let jobs = self.inner.jobs.lock().await;
                let job = jobs.get(&id)?;
                let has_a_file = job.config.place.with(|_| ()).is_some();
                let is_a_file = job.stage == Stage::Fetching || job.stage == Stage::Idle;
                if has_a_file || !is_a_file {
                    return None;
                }
                match job.status.state {
                    JobState::Failed => {
                        let why = job.status.error.clone().unwrap_or_default();
                        return Some(format!("left to the browser, which already has it: {why}"));
                    }
                    JobState::Queued if !job.waiting => {}
                    JobState::Running => {}
                    _ => return None,
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        None
    }

    /// Takes a download off the list and out of History, as if it had never
    /// been asked for.
    async fn forget_job(&self, id: JobId) {
        let Some(job) = self.inner.jobs.lock().await.remove(&id) else { return };
        if let Some(path) = job.claimed {
            self.inner.claimed.lock().await.remove(&path);
        }
        if let Some((store, row)) = row_of(&self.inner, id).await
            && let Err(error) = store.remove_job(row)
        {
            tracing::warn!(%error, "could not forget a download nobody wanted");
        }
        forget_row(&self.inner, id).await;
    }

    /// The copy this machine already has of what is being asked for, and the
    /// size of what is being asked for as far as that had to be found out.
    ///
    /// The server is asked for the size only when nobody has said and there
    /// is something here to compare it with, so an ordinary download is not
    /// held up by this.
    async fn already_have(
        &self,
        request: &DownloadRequest,
        filename: &str,
        torrent: Option<&idm_torrent::Source>,
        folders: Vec<PathBuf>,
    ) -> (Option<idm_ipc::AlreadyHave>, Option<u64>) {
        let one_file = torrent.is_none()
            && !idm_net::stream::looks_like_manifest(&request.url)
            && (has_extension(filename) || !pages_are_videos(&request.url));
        let wanted = crate::already::Wanted {
            url: request.url.clone(),
            name: filename.to_owned(),
            hash: torrent.and_then(|source| source.declared_hash()),
            one_file,
        };
        let store = self.inner.store.clone();
        let found = tokio::task::spawn_blocking(move || {
            crate::already::candidates(store.as_deref(), &folders, &wanted)
        })
        .await
        .unwrap_or_default();

        let mut size = request.size_hint;
        if found.is_empty() {
            return (None, size);
        }
        if !one_file {
            return (crate::already::choose(found, None), size);
        }
        if size.is_none() {
            size = size_from_server(request, self.proxy_for(&request.url).await).await;
        }
        (crate::already::choose(found, size), size)
    }

    async fn proxy_for(&self, url: &str) -> idm_net::client::ProxyMode {
        let settings = self.inner.settings.lock().await.clone();
        crate::proxy::mode_for(&settings, url).await
    }

    /// Adds a job to the list, after everything already in it.
    ///
    /// The one way in, because the place in the order has to be worked out
    /// under the same lock that adds it: two downloads arriving together
    /// would otherwise be given the same one.
    async fn join_the_list(&self, id: JobId, mut record: JobRecord) {
        if record.waiting {
            stand_down(&self.inner).await;
        }
        let position = {
            let mut jobs = self.inner.jobs.lock().await;
            let position =
                jobs.values().map(|job| job.status.position).max().map_or(0, |last| last + 1);
            record.status.position = position;
            jobs.insert(id, record);
            position
        };
        write_positions(&self.inner, &[(id, position)]).await;
    }

    /// Puts downloads in the order somebody dragged them into.
    ///
    /// What is already running stays running: this decides what starts next,
    /// and stopping a transfer to start another would throw away the very
    /// thing the drag was meant to hurry.
    async fn reorder_jobs(&self, order: Vec<JobId>) -> Response {
        let moved = {
            let mut jobs = self.inner.jobs.lock().await;
            // The rest keep the order they had, after everything named. Only
            // those with something left to do: a finished row's place means
            // nothing, and rewriting History's would be churn.
            let mut rest: Vec<(i64, JobId)> = jobs
                .iter()
                .filter(|(id, job)| {
                    !order.contains(id)
                        && !matches!(job.status.state, JobState::Completed | JobState::Cancelled)
                })
                .map(|(id, job)| (job.status.position, *id))
                .collect();
            rest.sort_by_key(|(position, id)| (*position, id.0));

            let mut moved = Vec::new();
            let mut place = 0;
            for id in order.into_iter().chain(rest.into_iter().map(|(_, id)| id)) {
                // One that has gone since the list was drawn is not a fault.
                let Some(job) = jobs.get_mut(&id) else { continue };
                if job.status.position != place {
                    job.status.position = place;
                    moved.push((id, place));
                }
                place += 1;
            }
            moved
        };
        write_positions(&self.inner, &moved).await;
        self.status(None).await
    }

    /// How many jobs have been handed a slot and not yet finished.
    ///
    /// The number the limit actually governs. Counting running jobs instead
    /// would miss one that has been started but whose task has not run yet.
    #[cfg(test)]
    async fn outstanding(&self) -> usize {
        self.inner
            .jobs
            .lock()
            .await
            .values()
            .filter(|job| {
                !job.waiting
                    && !job.picking
                    && matches!(job.status.state, JobState::Queued | JobState::Running)
            })
            .count()
    }

    #[cfg(test)]
    async fn waiting(&self) -> usize {
        self.inner.jobs.lock().await.values().filter(|job| job.waiting).count()
    }

    /// Starts a paused download again.
    async fn resume(&self, id: JobId) -> Response {
        let ready = {
            let mut jobs = self.inner.jobs.lock().await;
            match jobs.get_mut(&id) {
                None => return Response::Rejected { reason: "no such download".into() },
                Some(job)
                    if matches!(
                        job.status.state,
                        JobState::Running | JobState::Queued | JobState::Completed
                    ) =>
                {
                    return Response::Rejected {
                        reason: match job.status.state {
                            JobState::Completed => "that download has already finished",
                            _ => "that download is already going",
                        }
                        .into(),
                    };
                }
                Some(job) => {
                    job.go_on();
                    true
                }
            }
        };

        if ready {
            write_state(&self.inner, id, JobState::Queued, None).await;
            pump(Arc::clone(&self.inner)).await;
        }
        Response::Accepted { id }
    }

    /// Starts a failed download again from its History row.
    ///
    /// `resume` above only ever finds the job in `self.inner.jobs`, which is
    /// rebuilt on every start from `jobs_to_restore()` alone. A failure
    /// somebody dismissed is not in that, nor is anything cancelled, so once
    /// the engine that stopped it has restarted there is nothing left in
    /// memory for `resume` to find. The `.idmpart` and its journal are still on
    /// disk regardless, exactly as they are for a paused download, so this
    /// rebuilds the same in-memory record `restore_interrupted` would have
    /// built, directly from the row, and hands it a fresh id.
    async fn resume_history(&self, row_id: i64, fresh_url: Option<String>) -> Response {
        // Vetted exactly as a new download would be, the same way
        // `refresh_url` vets its replacement. A fresh address is no more
        // trustworthy for having been typed into a window.
        if let Some(url) = &fresh_url {
            let probe = DownloadRequest { url: url.clone(), ..Default::default() };
            if let Err(reason) = probe.validate_with(true) {
                return Response::Rejected { reason };
            }
        }

        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: "there is no download history".into() };
        };
        // A second press waits, and then finds what the first one started.
        let _turn = self.inner.arriving.enter(&format!("row {row_id}")).await;

        // Already live under some id. Starting a second copy from the same
        // row would race it for the same bytes, so a failed one still on the
        // Downloads list is started where it stands, and anything else is
        // already going.
        let live = {
            let rows = self.inner.rows.lock().await;
            rows.iter().find(|&(_, &row)| row == row_id).map(|(id, _)| *id)
        };
        if let Some(id) = live {
            let failed = self
                .inner
                .jobs
                .lock()
                .await
                .get(&id)
                .is_some_and(|job| job.status.state == JobState::Failed);
            return match fresh_url {
                _ if !failed => {
                    Response::Rejected { reason: "that download is already going".into() }
                }
                Some(url) => self.refresh_url(id, url, None, None).await,
                None => self.resume(id).await,
            };
        }

        let row = match store.job(row_id) {
            Ok(Some(row)) => row,
            Ok(None) => return Response::Rejected { reason: "no such download".into() },
            Err(error) => return Response::Error { message: error.to_string() },
        };

        match row.state {
            idm_store::JobState::Completed => {
                return Response::Rejected { reason: "that download has already finished".into() };
            }
            // Both terminal states that left bytes on disk. A cancelled
            // download is as resumable as a failed one -- the files were
            // thrown away, but the user asking again is asking for it to
            // start over, not to be told it cannot.
            idm_store::JobState::Failed | idm_store::JobState::Cancelled => {}
            // Queued, Running or Paused: still live, or the row is stale
            // because the engine has not caught up with it yet either way.
            _ => return Response::Rejected { reason: "that download is already going".into() },
        }

        // The replacement wins from here on, and is written back to the row:
        // a download picked up from History a second time should start from
        // the address that worked, not the one that expired.
        let url = match &fresh_url {
            Some(url) => {
                if let Err(error) = store.set_job_url(row.id, url) {
                    tracing::warn!(%error, "could not record the new address");
                }
                url.clone()
            }
            None => row.url.clone(),
        };

        let id = JobId(self.inner.next_id.fetch_add(1, Ordering::SeqCst));
        let mut config = DownloadConfig::new(url.clone(), PathBuf::from(&row.output_dir));
        config.filename = Some(row.filename.clone());
        config.conn.per_host_max = self.inner.max_connections;
        config.referrer = row.referrer.clone();
        says_who(&mut config, row.user_agent.as_deref());
        config.mirrors = row.mirrors.clone();
        config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::within(
            row.speed_limit.max(0) as u64,
            queue_limiter(&self.inner, row.queue_id).await,
        )));
        config.http.proxy =
            crate::proxy::mode_for(&self.inner.settings.lock().await.clone(), &config.url).await;
        // Nothing typed to recover: a password supplied for one download is
        // never written down, so a download picked up from History falls
        // back to whatever is saved for the site, as it always has.
        self.attach_credential(&mut config, None).await;
        config.profiles =
            self.inner.store.clone().map(|store| store as Arc<dyn idm_core::sched::ProfileStore>);
        if fresh_url.is_none() {
            config.expected = what_it_was(&row);
        }

        // Its name again only where its bytes are waiting under it. Since it
        // stopped, the name may have gone to something else, and one with
        // nothing to carry on from is given a free one as it starts.
        let destination = PathBuf::from(&row.output_dir).join(&row.filename);
        let claimed = (has_part_file(&destination)
            && self.inner.claimed.lock().await.insert(destination.clone()))
        .then_some(destination);
        // Whatever queue it was in before, so starting a download again from
        // History does not quietly promote it past everything in that queue.
        let queue = row.queue_id;
        let status = JobStatus {
            id,
            url: url.clone(),
            filename: row.filename.clone(),
            output_dir: row.output_dir.clone(),
            state: JobState::Queued,
            downloaded: row.downloaded,
            total: row.total,
            bytes_per_sec: 0.0,
            connections: 0,
            error: None,
            retry_in_secs: None,
            note: None,
            error_kind: None,
            queue,
            // Shown because it is in force: the limiter above was built
            // with it.
            speed_limit: row.speed_limit.max(0) as u64,
            position: 0,
            // Nothing torrent-shaped is known at this point; `record_torrent`
            // fills it in once the swarm says something.
            torrent: None,
            // Filled in by `status`, from the queue table as it stands when
            // the window asks.
            queue_name: None,
            already: None,
            can_rename: false,
        };

        self.inner.rows.lock().await.insert(id, row.id);
        self.join_the_list(
            id,
            JobRecord {
                status,
                abort: None,
                claimed,
                config: Box::new(config),
                waiting: true,
                queue,
                attempts: 0,
                last_progress: std::time::Instant::now(),
                stage: Stage::Idle,
                dismissed: false,
                picking: false,
                pick_by: None,
                // Whatever was chosen the first time. Asking again would be
                // the better of the two mistakes, but the answer is known.
                torrent_files: chosen_files(row.torrent_files.as_deref()),
                video_at: None,
                made: None,
                signed_out: row.needs_browser_auth,
                login_typed: false,
            },
        )
        .await;

        write_state(&self.inner, id, JobState::Queued, None).await;
        pump(Arc::clone(&self.inner)).await;
        Response::Accepted { id }
    }

    /// Brings interrupted downloads back after a restart.
    ///
    /// The bytes and the journal beside them already survive a crash; this
    /// is only the decision to act on that. Anything that was running when
    /// the engine stopped has been put back in the queue by the store, so what
    /// is restored here is a list of jobs the user can see and resume, with
    /// their progress intact.
    ///
    /// One the user paused comes back paused, whatever the setting says. The
    /// setting is about what was interrupted, and that one was not.
    ///
    /// One the browser sent cookies with goes on like any other. The cookies
    /// were deliberately not kept, so the server may refuse it, and it then
    /// says that the browser has to start it again. That used to be said
    /// without trying, and nearly every site sets a cookie on everybody:
    /// most of what came from a browser never carried on by itself.
    ///
    /// A download that failed comes back as failed, with what it said at the
    /// time, and never starts on its own: it is waiting for an answer. It is
    /// not in the count, which is of the ones that were interrupted.
    pub async fn restore_interrupted(&self) -> Restored {
        let Some(store) = self.inner.store.clone() else {
            return Restored::default();
        };
        let rows = match store.jobs_to_restore() {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "could not read interrupted downloads");
                return Restored::default();
            }
        };

        let auto = self.inner.settings.lock().await.resume_on_start;
        let mut restored = Restored::default();

        for row in rows {
            let id = JobId(self.inner.next_id.fetch_add(1, Ordering::SeqCst));

            let mut config = DownloadConfig::new(row.url.clone(), PathBuf::from(&row.output_dir));
            config.filename = Some(row.filename.clone());
            config.conn.per_host_max = self.inner.max_connections;
            config.referrer = row.referrer.clone();
            says_who(&mut config, row.user_agent.as_deref());
            config.mirrors = row.mirrors.clone();
            config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::within(
                row.speed_limit.max(0) as u64,
                queue_limiter(&self.inner, row.queue_id).await,
            )));
            config.http.proxy =
                crate::proxy::mode_for(&self.inner.settings.lock().await.clone(), &config.url)
                    .await;
            // As in `resume_history`: a typed password was never stored.
            self.attach_credential(&mut config, None).await;
            config.profiles = self
                .inner
                .store
                .clone()
                .map(|store| store as Arc<dyn idm_core::sched::ProfileStore>);

            // Still waiting to hear whether it is wanted. Looked up afresh:
            // the copy it is about may have been thrown away since.
            let already = (row.error_kind.as_deref() == Some(crate::already::CODE))
                .then(|| self.still_have(&row))
                .flatten();

            config.expected = what_it_was(&row);
            let failed = row.state == idm_store::JobState::Failed;
            let held = row.state == idm_store::JobState::Paused;
            let starts = auto && !held;
            let status = JobStatus {
                id,
                url: row.url.clone(),
                filename: row.filename.clone(),
                output_dir: row.output_dir.clone(),
                // Queued only when it is actually going to start; otherwise
                // paused, which is what it is.
                state: match (failed, starts) {
                    (true, _) => JobState::Failed,
                    (_, true) => JobState::Queued,
                    (_, false) => JobState::Paused,
                },
                downloaded: row.downloaded,
                total: row.total,
                bytes_per_sec: 0.0,
                connections: 0,
                error: if failed {
                    // Rows from before the short form have only the long one.
                    row.error_summary.clone().or_else(|| row.error.clone())
                } else {
                    None
                },
                retry_in_secs: None,
                note: (failed && row.needs_browser_auth && is_shut_out(row.error_kind.as_deref()))
                    .then(|| BY_BROWSER.to_owned()),
                error_kind: if failed { row.error_kind.clone() } else { None },
                queue: row.queue_id,
                queue_name: None,
                // Whatever cap it was under before the restart.
                speed_limit: row.speed_limit.max(0) as u64,
                position: 0,
                // A restored torrent says nothing about its swarm until it
                // is running again and `record_torrent` hears from it.
                torrent: None,
                already,
                can_rename: false,
            };

            // The destination it was already using, so a new download
            // cannot be given the same name while this one is paused.
            // Nor be given the name of a failed one that got somewhere.
            let destination = PathBuf::from(&row.output_dir).join(&row.filename);
            let claimed = (!failed || has_part_file(&destination)).then_some(destination);
            if let Some(path) = &claimed {
                self.inner.claimed.lock().await.insert(path.clone());
            }
            self.inner.rows.lock().await.insert(id, row.id);
            self.join_the_list(
                id,
                JobRecord {
                    status,
                    abort: None,
                    claimed,
                    config: Box::new(config),
                    waiting: !failed,
                    queue: row.queue_id,
                    attempts: 0,
                    last_progress: std::time::Instant::now(),
                    stage: Stage::Idle,
                    dismissed: false,
                    picking: false,
                    pick_by: None,
                    // Whatever was chosen before the restart, so a resumed
                    // torrent does not quietly start fetching the files
                    // somebody had left out.
                    torrent_files: chosen_files(row.torrent_files.as_deref()),
                    video_at: None,
                    made: None,
                    signed_out: row.needs_browser_auth,
                    login_typed: false,
                },
            )
            .await;
            // Now that it is standing still until somebody says otherwise, it
            // is paused in the database too, where History looks for it.
            if !failed
                && !starts
                && !held
                && let Err(error) = store.set_job_state(row.id, idm_store::JobState::Paused, None)
            {
                tracing::warn!(%error, "could not record a download as paused");
            }
            restored.ids.push(id);
            restored.unfinished += usize::from(!failed);
        }

        if auto {
            pump(Arc::clone(&self.inner)).await;
        }
        tracing::info!(unfinished = restored.unfinished, auto, "restored downloads");
        restored
    }

    /// What a stored download that was waiting on the question is about now.
    fn still_have(&self, row: &idm_store::StoredJob) -> Option<idm_ipc::AlreadyHave> {
        let torrent = idm_torrent::Source::parse(&row.url);
        let wanted = crate::already::Wanted {
            url: row.url.clone(),
            name: row.filename.clone(),
            hash: torrent.as_ref().and_then(|source| source.declared_hash()),
            one_file: torrent.is_none(),
        };
        let folders = [PathBuf::from(&row.output_dir), self.inner.output_dir.clone()];
        let found = crate::already::candidates(self.inner.store.as_deref(), &folders, &wanted);
        crate::already::choose(found, row.total)
    }

    async fn status(&self, id: Option<JobId>) -> Response {
        // Read before the job lock, not under it, and kept in the order the
        // two locks are taken everywhere else in this file.
        let queues = self.inner.queues.lock().await.clone();

        let jobs = self.inner.jobs.lock().await;
        let mut listed: Vec<JobStatus> = match id {
            Some(wanted) => jobs.get(&wanted).map(|job| job.status.clone()).into_iter().collect(),
            None => {
                jobs.values().filter(|job| !job.dismissed).map(|job| job.status.clone()).collect()
            }
        };
        // They come out of a map, whose order is nobody's and can change
        // between two calls. The order they start in is the one that means
        // something; the id settles a tie.
        listed.sort_by_key(|job| (job.position, job.id.0));
        // Filled in here rather than stored on the job, so renaming a queue
        // shows up on everything in it without touching a single record.
        for job in &mut listed {
            job.can_rename = jobs.get(&job.id).is_some_and(JobRecord::can_be_renamed);
            if let Some(view) = job.torrent.as_mut() {
                // The whole list only while somebody is being asked about
                // it. See `TorrentView::files`.
                if !view.choosing {
                    view.files.clear();
                }
                view.choose_within_secs = jobs
                    .get(&job.id)
                    .and_then(|record| record.pick_by)
                    .map(|by| by.saturating_duration_since(std::time::Instant::now()).as_secs());
            }
            job.queue_name = job
                .queue
                .and_then(|id| crate::queues::find(&queues, id))
                .map(|queue| queue.name.clone());
        }
        Response::Status { jobs: listed }
    }

    /// An unfinished job already fetching this address, if there is one.
    ///
    /// Matched on the address asked for, not the one redirects landed on: a
    /// signed CDN link is different every time, so comparing those would
    /// never match. A finished download is not a match -- asking again for
    /// something already on disk is a request for another copy, not a
    /// resume.
    ///
    /// With it, whether it is still on the list, as one cancelled or waved
    /// away is not.
    async fn unfinished_job_for(&self, url: &str) -> Option<(JobId, bool)> {
        self.inner
            .jobs
            .lock()
            .await
            .iter()
            .filter(|(_, job)| job.status.state != JobState::Completed)
            .filter(|(_, job)| job.config.url == url || job.status.url == url)
            .map(|(id, job)| (*id, !job.dismissed && job.status.state != JobState::Cancelled))
            .max_by_key(|(id, _)| id.0)
    }

    /// Continues a download that has been asked for once more, with whatever
    /// this time brought that would let it in.
    ///
    /// Cookies are never written down, so after a restart one that needed the
    /// browser's says to start it there again. Doing that led here, and here
    /// the fresh ones were dropped: it was refused, and said the same thing.
    async fn asked_again(&self, id: JobId, request: &DownloadRequest) -> Response {
        let typed = request
            .username
            .clone()
            .zip(request.password.clone())
            .filter(|(name, _)| !name.is_empty());
        let auth = match typed {
            Some(typed) => {
                let mut config = DownloadConfig::new(request.url.clone(), PathBuf::new());
                self.attach_credential(&mut config, Some(typed)).await;
                config.http.auth
            }
            None => None,
        };
        if let Some(job) = self.inner.jobs.lock().await.get_mut(&id)
            && job.status.state != JobState::Running
        {
            if request.cookies.is_some() {
                job.config.cookies.clone_from(&request.cookies);
                // Looked out for while it was asked for without them.
                job.config.expected = None;
                job.signed_out = false;
            }
            if request.referrer.is_some() {
                job.config.referrer.clone_from(&request.referrer);
            }
            if auth.is_some() {
                // Both of them: one asks what the file is, the other fetches.
                job.config.fetch.auth.clone_from(&auth);
                job.config.http.auth = auth;
                job.login_typed = true;
            }
            says_who(&mut job.config, request.user_agent.as_deref());
        }
        self.resume_or_report(id, request.again).await
    }

    /// Continues an existing job, or reports it if it needs no help.
    ///
    /// Either way the answer is the same id, so a caller that asked twice is
    /// pointed at the one download rather than told off.
    ///
    /// One waiting to hear whether it is wanted goes on waiting, unless this
    /// is somebody saying so. A browser that asks twice has not answered.
    async fn resume_or_report(&self, id: JobId, again: bool) -> Response {
        let leave_it = {
            let jobs = self.inner.jobs.lock().await;
            jobs.get(&id).is_some_and(|job| {
                matches!(job.status.state, JobState::Running | JobState::Queued)
                    || (job.status.already.is_some() && !again)
            })
        };
        if leave_it {
            return Response::Accepted { id };
        }
        match self.resume(id).await {
            // A refusal here means it did not need resuming after all.
            Response::Rejected { .. } => Response::Accepted { id },
            other => other,
        }
    }

    /// Stops a download and keeps everything it has.
    ///
    /// The difference from [`cancel`](Self::cancel) is what happens to the
    /// bytes: pausing keeps the part file and the journal, so resuming
    /// carries on from where it stopped rather than starting again.
    async fn pause(&self, id: JobId) -> Response {
        let outcome = {
            let mut jobs = self.inner.jobs.lock().await;
            match jobs.get_mut(&id) {
                None => return Response::Rejected { reason: format!("no such job: {id}") },
                Some(job) if job.status.state == JobState::Completed => {
                    return Response::Rejected { reason: "that download has finished".into() };
                }
                // Stopped here it would have a finished file under its own
                // name, nothing to carry on from, and all of it to fetch over.
                Some(job) if job.is_finishing() => {
                    return Response::Rejected {
                        reason: "all of it is here already, and is being checked".into(),
                    };
                }
                // Not started, so there is nothing to stop, and the question
                // it is waiting on is still to be answered.
                Some(job) if job.status.already.is_some() => return Response::Accepted { id },
                Some(job) => {
                    job.hold();
                    Response::Accepted { id }
                }
            }
        };
        self.settle_held(id).await;
        // A slot has just come free.
        pump(Arc::clone(&self.inner)).await;
        outcome
    }

    /// The fastest downloading has gone, up to this moment.
    pub async fn top_speed(&self) -> TopSpeed {
        read_top_speed(&self.inner).await
    }

    /// Everything about stopping a download that is not in its record.
    async fn settle_held(&self, id: JobId) {
        // The question goes with the task that was waiting on it. Left
        // behind, the row would go on saying it wants an answer that nobody
        // is listening for; resuming asks it again.
        self.inner.pickers.lock().await.remove(&id);
        self.inner.readers.lock().await.remove(&id);
        // Aborting the task is enough to stop every other kind of download,
        // because the task *is* the download. A torrent is not: it lives in
        // the session and would carry on talking to peers at full speed
        // behind a list that says Paused. Paused rather than removed, so
        // librqbit keeps its record of which pieces are verified.
        if let Some(torrent) = self.inner.live_torrents.lock().await.get(&id).cloned()
            && let Err(error) = torrent.pause().await
        {
            tracing::warn!(%error, "could not pause a torrent");
        }

        write_state(&self.inner, id, JobState::Paused, None).await;
        write_progress(&self.inner, Some(id)).await;
    }

    /// Stops everything that is under way or waiting its turn.
    ///
    /// All of it marked under one hold of the lock, so that no slot is ever
    /// seen to be free while there is still something to put in it.
    async fn pause_all(&self, wanted: impl Fn(JobId) -> bool) -> Response {
        let held: Vec<JobId> = {
            let mut jobs = self.inner.jobs.lock().await;
            jobs.iter_mut()
                .filter(|(id, job)| wanted(**id) && job.can_be_held())
                .map(|(id, job)| {
                    job.hold();
                    *id
                })
                .collect()
        };
        for id in held {
            self.settle_held(id).await;
        }
        // For what was not asked to stop, where only some were.
        pump(Arc::clone(&self.inner)).await;
        self.status(None).await
    }

    /// Starts everything that was stopped by hand, first in the list first.
    ///
    /// Marked together and only then offered slots, or the first one looked
    /// at would start rather than the one at the top.
    async fn resume_all(&self, wanted: impl Fn(JobId, JobState) -> bool) -> Response {
        let going: Vec<JobId> = {
            let mut jobs = self.inner.jobs.lock().await;
            jobs.iter_mut()
                .filter(|(id, job)| wanted(**id, job.status.state) && job.status.already.is_none())
                .map(|(id, job)| {
                    job.go_on();
                    *id
                })
                .collect()
        };
        for id in going {
            write_state(&self.inner, id, JobState::Queued, None).await;
        }
        pump(Arc::clone(&self.inner)).await;
        self.status(None).await
    }

    /// Calls a download something else, whether or not it is under way.
    async fn rename(&self, id: JobId, filename: String) -> Response {
        let Some(wanted) = sanitise_filename(&filename) else {
            return Response::Rejected { reason: "a file cannot be called that".into() };
        };
        // One that has a slot and no file yet is asking the server about it,
        // which is over in a moment. Stopping it instead would ask twice, and
        // some links are only good for once.
        for _ in 0..RENAME_TRIES {
            if let Some(answer) = self.rename_now(id, &wanted).await {
                return answer;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Response::Rejected {
            reason: "the server has not answered yet, so there is no file to rename. Try again \
                     once it is downloading, or pause it first"
                .into(),
        }
    }

    /// Does it if it can be done at this moment. `None` says ask again.
    async fn rename_now(&self, id: JobId, wanted: &str) -> Option<Response> {
        let refused = |reason: String| Some(Response::Rejected { reason });
        let mut jobs = self.inner.jobs.lock().await;
        let Some(job) = jobs.get_mut(&id) else {
            return refused(format!("no such job: {id}"));
        };
        if !job.can_be_renamed() {
            return refused("that download cannot be renamed now".into());
        }
        let old = job.status.filename.clone();
        // Renaming a film to its title is not asking for a file nothing opens.
        let name = match old.rsplit_once('.') {
            Some((_, extension)) if has_extension(&old) && !has_extension(wanted) => {
                format!("{wanted}.{extension}")
            }
            _ => wanted.to_owned(),
        };
        if name == old {
            return Some(Response::Accepted { id });
        }

        let dir = job.config.output_dir.clone();
        let (from, to) = (dir.join(&old), dir.join(&name));
        // Held until the files have moved, so that no new download can be
        // given the name in between.
        let mut claimed = self.inner.claimed.lock().await;
        // To Windows these are one name, and the file in the way is its own.
        let only_the_case = old.to_lowercase() == name.to_lowercase();
        if !only_the_case && (claimed.contains(&to) || to.exists() || has_part_file(&to)) {
            return refused(format!("there is already a file called {name} in that folder"));
        }

        let moved = if job.status.state == JobState::Running {
            match job.config.place.rename(&to) {
                Err(RenameError::TooSoon) => return None,
                moved => moved,
            }
        } else if job.status.state == JobState::Queued && !job.waiting {
            // Handed a slot, with its old name in hand, and not begun.
            return None;
        } else {
            move_working_files(&from, &to).map_err(RenameError::from)
        };
        if let Err(error) = moved {
            return refused(format!("the file could not be renamed: {error}"));
        }

        if job.claimed.is_some() {
            claimed.remove(&from);
            claimed.insert(to.clone());
            job.claimed = Some(to);
        }
        job.status.filename.clone_from(&name);
        job.config.filename = Some(name.clone());
        drop(claimed);
        drop(jobs);

        // With the row as well, or a restart would look for the bytes under
        // the old name, find none, and begin again.
        if let Some((store, row)) = row_of(&self.inner, id).await
            && let Err(error) = store.set_job_destination(row, &name, &dir.display().to_string())
        {
            tracing::warn!(%error, "could not record a download's new name");
        }
        Some(Response::Accepted { id })
    }

    /// Points a download at a new address, keeping the bytes it already has.
    ///
    /// The case this exists for is an expired link. A signed CDN URL stops
    /// working after a few hours, so a download paused overnight cannot be
    /// resumed from the address it was started with -- but the bytes on disk
    /// are still perfectly good, and the engine checks on resume that the new
    /// address serves the same file before appending to them.
    async fn refresh_url(
        &self,
        id: JobId,
        url: String,
        referrer: Option<String>,
        cookies: Option<String>,
    ) -> Response {
        // Vetted exactly as a new download would be. A refreshed address is
        // no more trustworthy than the first one.
        let probe = DownloadRequest { url: url.clone(), ..Default::default() };
        if let Err(reason) = probe.validate_with(true) {
            return Response::Rejected { reason };
        }

        let mut address = String::new();
        {
            let mut jobs = self.inner.jobs.lock().await;
            match jobs.get_mut(&id) {
                None => return Response::Rejected { reason: format!("no such job: {id}") },
                Some(job) if job.status.state == JobState::Completed => {
                    return Response::Rejected { reason: "that download has finished".into() };
                }
                // Stopped here it would have a finished file under its own
                // name, nothing to carry on from, and all of it to fetch over.
                Some(job) if job.is_finishing() => {
                    return Response::Rejected {
                        reason: "all of it is here already, and is being checked".into(),
                    };
                }
                Some(job) => {
                    if let Some(abort) = job.abort.take() {
                        abort.abort();
                    }
                    job.config.url = url.clone();
                    // Said of the address before this one.
                    job.config.expected = None;
                    address.clone_from(&url);
                    // Only what was actually given. A caller that pasted an
                    // address and nothing else means "the headers are still
                    // good", and clearing them would turn one expired thing
                    // into two.
                    if let Some(referrer) = referrer {
                        job.config.referrer = Some(referrer);
                    }
                    if let Some(cookies) = cookies {
                        job.config.cookies = Some(cookies);
                        job.signed_out = false;
                    }
                    job.status.url = url;
                    job.status.state = JobState::Queued;
                    job.status.error = None;
                    job.status.error_kind = None;
                    job.status.retry_in_secs = None;
                    // Said about the address that has just been replaced.
                    job.status.note = None;
                    job.status.already = None;
                    job.waiting = true;
                    job.attempts = 0;
                    job.dismissed = false;
                    job.made = None;
                }
            }
        }

        // Kept with the row as well, or a restart would bring the download
        // back pointing at the address that had already stopped working.
        if let Some((store, row)) = row_of(&self.inner, id).await
            && let Err(error) = store.set_job_url(row, &address)
        {
            tracing::warn!(%error, "could not record the new address");
        }
        write_state(&self.inner, id, JobState::Queued, None).await;
        pump(Arc::clone(&self.inner)).await;
        Response::Accepted { id }
    }

    /// Takes a failed download off the list, for good.
    ///
    /// Or one that turned out to be here already, which leaves no trace:
    /// nothing was downloaded, so there is nothing for History to say.
    async fn dismiss(&self, id: JobId) -> Response {
        let unwanted = {
            let jobs = self.inner.jobs.lock().await;
            jobs.get(&id).is_some_and(|job| job.status.already.is_some())
        };
        if unwanted {
            self.forget_job(id).await;
            return Response::Accepted { id };
        }

        match self.inner.jobs.lock().await.get_mut(&id) {
            None => return Response::Rejected { reason: format!("no such job: {id}") },
            Some(job) if job.status.state != JobState::Failed => {
                return Response::Rejected { reason: "that download has not failed".into() };
            }
            Some(job) => job.dismissed = true,
        }
        if let Some((store, row)) = row_of(&self.inner, id).await
            && let Err(error) = store.unlist_job(row)
        {
            tracing::warn!(%error, "could not record that a failure was dismissed");
        }
        Response::Accepted { id }
    }

    /// Stops a download and throws away what it had.
    ///
    /// What it was working on goes: the part file and its journal, both named
    /// after the destination and written by us. And the file itself, when
    /// every byte is here and it is only being looked over, or a download
    /// that History calls cancelled would be left sitting in the folder. Once
    /// it has finished it is the user's, and nothing here touches it.
    async fn cancel(&self, id: JobId) -> Response {
        let claimed = {
            let mut jobs = self.inner.jobs.lock().await;
            match jobs.get_mut(&id) {
                None => return Response::Rejected { reason: format!("no such job: {id}") },
                // Over by the time the button was pressed. A torrent that is
                // still being shared can be stopped.
                Some(record)
                    if record.status.state == JobState::Completed
                        && !record.status.torrent.as_ref().is_some_and(|view| view.seeding) =>
                {
                    return Response::Rejected { reason: "that download has finished".into() };
                }
                Some(record) => {
                    let was_finishing = record.is_finishing();
                    if let Some(abort) = record.abort.take() {
                        abort.abort();
                    }
                    record.status.state = JobState::Cancelled;
                    // Nothing went wrong, so there is nothing to report. The
                    // state is the whole story.
                    record.status.error = None;
                    record.status.error_kind = None;
                    record.status.already = None;
                    record.waiting = false;
                    stop_asking(record);
                    let made = record.made.take().filter(|_| was_finishing);
                    (record.claimed.clone(), record.video_at.take(), made)
                }
            }
        };
        let (claimed, video, made) = claimed;
        if let Some(made) = made {
            throw_away(made).await;
        }
        if let Some(video) = video {
            // yt-dlp is not killed, only no longer listened to, and stops at
            // the next thing it says. See `video::fetch_with`.
            tokio::spawn(async move {
                for wait in [2, 5, 15] {
                    tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                    let video = video.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        crate::video::clear_leftovers(&video);
                    })
                    .await;
                }
            });
        }

        self.inner.pickers.lock().await.remove(&id);
        self.inner.readers.lock().await.remove(&id);

        // After the abort, so the writer is not still holding them.
        if let Some(path) = claimed {
            idm_net::stream::clear_pieces(&path);
            for suffix in ["idmpart", "idmjrn"] {
                let mut working = path.clone().into_os_string();
                working.push(".");
                working.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(working));
            }
        }

        // Out of the session altogether, so it stops talking to peers and
        // stops being resumed by anything later.
        //
        // The files are kept, which is where this parts company with
        // cancelling any other download: above, the part file and journal are
        // deleted, because they are scratch work nothing else could want. A
        // torrent writes its real files in their real place, under names that
        // came from the metadata -- and, because resuming requires writing
        // into files that already exist, some of those files may have been
        // there before this job and belong to somebody else. Deleting them on
        // a cancel is not a risk worth taking to save some disk.
        if let Some(torrent) = self.inner.live_torrents.lock().await.remove(&id) {
            if let Err(error) = torrent.remove(false).await {
                tracing::warn!(%error, "could not remove a cancelled torrent from the session");
            }
            // A paused torrent's task is long gone, so its guard cannot be
            // the one to notice this was the last: the removal here is.
            stop_torrents_when_idle(&self.inner);
        }

        write_state(&self.inner, id, JobState::Cancelled, None).await;
        release_claim(&self.inner, id).await;
        // The download task drops this mapping itself once it stops, but it
        // was aborted above and never reached that line. Left behind, the row
        // still looks live for the rest of the process, and History's Resume
        // refuses to start a download it believes is already going. After
        // `write_state`, which needs the mapping to find the row.
        forget_row(&self.inner, id).await;
        pump(Arc::clone(&self.inner)).await;
        Response::Accepted { id }
    }
}

/// How many tenths of a second a new name waits for a download to have a file.
const RENAME_TRIES: u32 = 50;

/// How long a running download may move no bytes before it is treated as
/// disconnected.
///
/// Generous, because durable progress advances at checkpoints rather than
/// continuously, and a genuinely slow link can go a while between them. Short
/// enough that a user watching a dead download is told within half a minute
/// instead of staring at "running" at 0 B/s indefinitely.
const STALL_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Watches running downloads for ones that have quietly stopped moving.
///
/// Killing the server mid-download does not raise an error in the scheduler:
/// claims are still available, workers take them, fail against a closed port
/// in milliseconds, release them and go round again. The loop is never idle,
/// so the stall detector inside the download never fires, and the job sits in
/// `Running` at 0 B/s for as long as the outage lasts. Correct, in that it
/// recovers the moment the server returns -- but it tells the user nothing
/// and retries without pause.
///
/// So progress is watched from out here, where "no bytes for a while" is
/// visible, and a download that has stopped moving is pushed down the same
/// path as an outright failure: stop, say so, wait, try again.
/// What the limiter should be set to, and whether anything may run.
///
/// The one place the precedence lives. A rule in force wins over the
/// engine-wide limit rather than being combined with it, which is what
/// makes "a megabyte a second normally, full speed overnight" expressible;
/// taking the lower of the two would silently make it impossible. With no
/// rule in force the engine-wide limit applies unchanged.
///
/// Except that an allowance that is used up beats them all. It is there for a
/// connection that costs money, and "full speed overnight" did not mean that.
async fn effective_action(inner: &Arc<Inner>) -> crate::schedule::Action {
    if inner.spent_until.lock().await.is_some() {
        return crate::schedule::Action::Stop;
    }
    let rules = inner.rules.lock().await.clone();
    match crate::schedule::in_force(crate::schedule::now(), &rules) {
        Some(action) => action,
        None => {
            let limit = inner.settings.lock().await.speed_limit_bytes_per_sec;
            crate::schedule::Action::Limit(limit)
        }
    }
}

/// Puts the schedule's answer into effect, and says whether it changed.
///
/// A stop window is a limit of nothing *and* a gate on starting anything;
/// the limiter is left alone for it, because the downloads it would apply
/// to are being taken off the road entirely.
async fn apply_schedule(inner: &Arc<Inner>) -> bool {
    let action = effective_action(inner).await;
    let changed = {
        // One hold, not two readings: what was in force and what now is
        // have to be decided together, or two of these racing could each
        // see the other's answer as the previous one and both report no
        // change.
        let mut in_force = inner.in_force.lock().await;
        let was = std::mem::replace(&mut *in_force, action);
        was != action
    };

    if let crate::schedule::Action::Limit(bytes) = action {
        inner.limiter.set_rate(bytes);
    }
    changed
}

/// Seconds since 1970.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How often what has come in is counted, and so how far past an allowance a
/// download can get.
const COUNT_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// How often the count is written down while it is changing.
const RECORD_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

/// The fastest downloading has gone, from the first download being asked for
/// to the last one being over.
///
/// Kept here and not in the window. The window is told nothing while it is
/// hidden, which is most of a long download, and what it can work out for
/// itself is the top of the minute it has a graph of.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct TopSpeed {
    pub bytes_per_sec: f64,
    /// Which stretch of downloading it belongs to. Another number is another
    /// stretch, and nothing seen before it counts.
    pub run: u64,
    going: bool,
}

impl TopSpeed {
    /// Takes one reading. `going` is whether anything is unfinished: a pause
    /// is not an end.
    fn saw(&mut self, going: bool, bytes_per_sec: f64) {
        if going && !self.going {
            *self = Self { run: self.run + 1, ..Self::default() };
        }
        self.going = going;
        self.bytes_per_sec = self.bytes_per_sec.max(bytes_per_sec);
    }
}

async fn read_top_speed(inner: &Inner) -> TopSpeed {
    let (going, now) = {
        let jobs = inner.jobs.lock().await;
        let unfinished = |job: &&JobRecord| {
            job.status.already.is_none()
                && !matches!(
                    job.status.state,
                    JobState::Completed | JobState::Failed | JobState::Cancelled
                )
        };
        let running = jobs.values().filter(|job| job.status.state == JobState::Running);
        (
            jobs.values().any(|job| unfinished(&job)),
            running.map(|job| job.status.bytes_per_sec).sum(),
        )
    };
    let mut top = inner.top_speed.lock().await;
    top.saw(going, now);
    *top
}

/// Counts everything downloaded, and stops it when the allowance is used up.
///
/// Counted whether or not there is an allowance, so that setting one half way
/// through a day does not begin with that day's downloads forgotten.
fn start_counting_data(inner: Arc<Inner>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }

    let mut saved = inner.settings_saved.subscribe();
    tokio::spawn(async move {
        let path = inner.settings_file.with_file_name("allowance.json");
        let mut counted = 0;
        let mut recorded = *inner.allowance.lock().await;
        let mut recorded_at = std::time::Instant::now();
        loop {
            // On the same clock because it is the same question, how much
            // came in this second.
            read_top_speed(&inner).await;
            let (limit, hours) = {
                let settings = inner.settings.lock().await;
                (settings.data_allowance_bytes, settings.data_allowance_hours)
            };
            let passed = inner.limiter.passed();
            let (now_used, until) = {
                let mut allowance = inner.allowance.lock().await;
                let until = allowance.count(passed - counted, unix_now(), limit, hours);
                (*allowance, until)
            };
            counted = passed;

            let was = std::mem::replace(&mut *inner.spent_until.lock().await, until);
            let turned = was.is_some() != until.is_some();
            if now_used != recorded && (turned || recorded_at.elapsed() >= RECORD_EVERY) {
                now_used.save(&path);
                (recorded, recorded_at) = (now_used, std::time::Instant::now());
            }
            // Whether or not this is what changed it: a save of the settings
            // applies the schedule too, and stops nothing.
            if turned {
                apply_schedule(&inner).await;
                enforce_stop(&inner).await;
                pump(Arc::clone(&inner)).await;
            }

            tokio::select! {
                () = tokio::time::sleep(COUNT_EVERY) => {}
                _ = saved.changed() => {}
            }
        }
    });
}

/// How often it is asked whether any followed list is due.
const FOLLOW_TICK: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Looks at followed lists as they come due, and downloads what is new.
fn start_following(inner: Arc<Inner>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }

    tokio::spawn(async move {
        loop {
            let due: Vec<crate::follows::Follow> = {
                let follows = inner.follows.lock().await;
                let now = unix_now();
                follows.iter().filter(|follow| follow.is_due(now)).cloned().collect()
            };
            // One at a time. They are nearly always all the same site, which
            // takes a dozen questions at once for a robot.
            for follow in due {
                look_at_followed(&inner, &follow).await;
            }
            tokio::select! {
                () = tokio::time::sleep(FOLLOW_TICK) => {}
                () = inner.follow_added.notified() => {}
            }
        }
    });
}

async fn look_at_followed(inner: &Arc<Inner>, follow: &crate::follows::Follow) {
    let (id, url) = (follow.id, follow.url.as_str());
    let engine = Engine { inner: Arc::clone(inner) };
    let settings = inner.settings.lock().await.clone();
    let proxy = crate::proxy::mode_for(&settings, url).await;
    // Asked first, because what the list holds counts as dealt with once it
    // has been read. With the drive unplugged every new video was refused, and
    // never thought of again when it was plugged back in.
    let listed = if let Err(reason) = folder_to_use(inner, &settings) {
        Err(reason)
    } else if follow.feed {
        read_feed(url, proxy).await.map(|feed| feed.items)
    } else {
        Engine::videos_of(url, &proxy, follow.to_read()).await
    };

    let new = {
        let mut follows = inner.follows.lock().await;
        // Unfollowed while the site was answering.
        let Some(follow) = follows.iter_mut().find(|follow| follow.id == id) else { return };
        let new = match listed {
            Ok(listed) => follow.take_in(&listed, unix_now()),
            Err(why) => {
                follow.went_wrong(why, unix_now());
                Vec::new()
            }
        };
        crate::follows::save(&inner.settings_file.with_file_name("follows.json"), &follows);
        new
    };

    let client = ClientInfo { name: idm_ipc::DESKTOP_CLIENT.to_owned(), client_id: None };
    for video in new {
        let request =
            idm_ipc::DownloadRequest { filename: video.name, url: video.url, ..Default::default() };
        if let Response::Rejected { reason } = engine.enqueue(&client, request).await {
            tracing::warn!(%reason, "a new video in a followed list was not taken");
        }
    }
}

/// Fetches a feed, and says in words what else it was.
async fn read_feed(
    url: &str,
    proxy: idm_net::client::ProxyMode,
) -> Result<crate::feed::Feed, String> {
    let mut config = DownloadConfig::new(url.to_owned(), PathBuf::new());
    config.http.proxy = proxy;
    let whole = idm_net::download::small_file(&config, crate::feed::MOST_BYTES);
    let bytes = tokio::time::timeout(crate::feed::PATIENCE, whole)
        .await
        .map_err(|_| "the site took too long to answer".to_owned())?
        .map_err(|error| Failure::from(error).summary)?;
    crate::feed::read(&String::from_utf8_lossy(&bytes), url)
        .ok_or_else(|| "that address is not a feed".to_owned())
}

/// Keeps the speed limit in step with the time of day.
///
/// Wakes at each boundary rather than polling, because a schedule's
/// boundaries are minutes apart at the closest and days apart at the
/// furthest. The wait is capped all the same: a laptop that slept through
/// a boundary, a clock put right by hand and the night the clocks go
/// forward all move local time underneath a sleeping task, and a cap is
/// what notices.
fn start_bandwidth_schedule(inner: Arc<Inner>) {
    // As the watchdog: an engine built outside a runtime has nothing to
    // schedule, and spawning there would panic.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }

    tokio::spawn(async move {
        loop {
            // Read before the rules are applied rather than after. A boundary
            // passing in between is then a second away at most, where it
            // would otherwise be taken as dealt with and slept through.
            let read_at = crate::schedule::now_to_the_second();
            let changed = apply_schedule(&inner).await;
            if changed {
                // Only on a change, so a download is not torn down and put
                // back every ten minutes for the whole of a stop window.
                enforce_stop(&inner).await;
                pump(Arc::clone(&inner)).await;
            }

            until_the_next_look(&inner, read_at).await;
        }
    });
}

/// Sleeps until the schedule could have something new to say.
///
/// Which is at the next boundary, or as soon as the rules change. Without
/// the second, a rule added for two minutes from now waited on a sleep that
/// was measured before it existed, and came into force up to ten late.
async fn until_the_next_look(inner: &Inner, (now, second): (crate::schedule::LocalTime, u8)) {
    let seconds = crate::schedule::seconds_to_sleep(now, second, &inner.rules.lock().await);
    tokio::select! {
        () = tokio::time::sleep(std::time::Duration::from_secs(seconds)) => {}
        () = inner.rules_changed.notified() => {}
    }
}

/// Takes running downloads off the road when a stop window begins.
///
/// They go back to being queued and waiting, which is where they were
/// before the scheduler handed them a slot -- not paused. Paused is the
/// user's word: a download the schedule had paused would be
/// indistinguishable from one they paused themselves, so closing the app
/// inside a window would leave downloads stopped with nobody to start them
/// again. A queued one simply waits, and `pump` starts it when the window
/// ends.
///
/// Aborting mid-transfer is the established move here -- the stall
/// watchdog and the retry path both do it -- and the journal keeps the
/// bytes, so what resumes carries on rather than starting over.
///
/// A torrent has to be paused as well, exactly as `Engine::pause` does it and
/// for the same reason: its bytes arrive through the session, which carries
/// on perfectly well without the task that was watching.
///
/// One whose bytes are all here is left to finish. It is using no bandwidth,
/// and being put back in the queue from halfway through a scan or an unpack
/// would have it fetched all over again when the window ended.
async fn enforce_stop(inner: &Arc<Inner>) {
    if *inner.in_force.lock().await != crate::schedule::Action::Stop {
        return;
    }

    let running: Vec<JobId> = {
        let jobs = inner.jobs.lock().await;
        jobs.iter().filter(|(_, job)| may_be_stopped(job)).map(|(id, _)| *id).collect()
    };

    for id in running {
        {
            let mut jobs = inner.jobs.lock().await;
            // Asked again under the lock that acts on the answer: it may
            // have finished since the list was made.
            let Some(job) = jobs.get_mut(&id).filter(|job| may_be_stopped(job)) else { continue };
            if let Some(abort) = job.abort.take() {
                abort.abort();
            }
            job.status.state = JobState::Queued;
            job.status.bytes_per_sec = 0.0;
            job.status.connections = 0;
            // Back to where `pump` found it, so the window ending starts it
            // again with no further bookkeeping.
            job.waiting = true;
        }

        let torrent = inner.live_torrents.lock().await.get(&id).cloned();
        if let Some(torrent) = torrent
            && let Err(error) = torrent.pause().await
        {
            tracing::warn!(%error, "could not pause a torrent for the schedule");
        }
    }
}

/// Whether a stop window should take this one off the road.
fn may_be_stopped(job: &JobRecord) -> bool {
    job.status.state == JobState::Running && job.stage != Stage::Finishing
}

/// How long this download may be silent before the watchdog acts.
///
/// Longer each time silence is all it got, and back to [`STALL_AFTER`] the
/// moment bytes arrive, which is what clears `attempts`. Some servers take a
/// minute to say anything because they are building the file being asked for;
/// a fixed limit would cut every attempt off at the same point and never see
/// the first byte of it.
fn patience(attempts: u32) -> std::time::Duration {
    STALL_AFTER * attempts.saturating_add(1).min(10)
}

/// Whether a download has gone quiet in the way a retry can cure.
///
/// Bytes reaching the disk, and nothing else. The reported rate is a decaying
/// average, so a download that stopped dead still shows tens of KB/s a minute
/// later -- which is both why this cannot test the rate, and why the window
/// shows a speed for a download that is not moving until the retry zeroes it.
///
/// Never a torrent, and that is the point of this being a function with a
/// name. Aborting a torrent achieves nothing: `run_torrent` finds the same
/// torrent still in `live_torrents` and resumes it on the next lap, so all
/// the retry does is flap the job through Reconnecting, rewrite its row, and
/// leave it looking interrupted if the app closes mid-lap. Until 0.4.0 that
/// happened to every torrent every thirty seconds for its entire life,
/// because `record_torrent` never touched `last_progress` the way the HTTP
/// side does.
///
/// That timestamp is honest now, and the exclusion still belongs here: a
/// torrent with no peers is not a stall in the sense this was built for.
/// There is no dead host to stop re-dialling, librqbit keeps announcing on
/// its own schedule, and the only cure is peers arriving. [`Stage`] is what
/// says so, for a torrent and for everything else that has its own reasons to
/// be quiet.
///
/// Nor one with every byte it was promised. What is left for it is reading
/// the file back to check it, which on a large one takes longer than the
/// limit and moves nothing.
fn looks_stalled(job: &JobRecord) -> bool {
    job.status.state == JobState::Running
        && job.stage == Stage::Fetching
        && job.last_progress.elapsed() >= patience(job.attempts)
        && job.status.total.is_none_or(|total| job.status.downloaded < total)
}

/// Whether a speed limit is what is keeping this download quiet.
///
/// Under a very low one, a dozen connections each spending a chunk's worth
/// of allowance can be silent for longer than the watchdog allows. That is
/// the limit doing as it was told, and starting again would only cost more.
fn held_by_a_limit(job: &JobRecord) -> bool {
    job.config.fetch.limiter.as_ref().is_some_and(|limiter| limiter.is_holding())
}

/// How often how far a download has got is written down.
///
/// Seldom, because it is only for the next start: what decides where a
/// download resumes is on disk beside it. What this buys is a list that says
/// 60% rather than 0% until that has been read.
const WRITE_PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// Writes down where jobs stand in the order, so a restart keeps it.
async fn write_positions(inner: &Inner, positions: &[(JobId, i64)]) {
    let Some(store) = inner.store.clone() else { return };
    let rows = inner.rows.lock().await.clone();
    for (id, position) in positions {
        let Some(row) = rows.get(id) else { continue };
        if let Err(error) = store.set_job_position(*row, *position) {
            tracing::warn!(%error, "could not record the order of the downloads");
        }
    }
}

/// Records how far downloads have got: the running ones, or just `only`.
///
/// Until 0.5.0 this was written once, at the end, so anything interrupted
/// came back claiming to have nothing.
async fn write_progress(inner: &Inner, only: Option<JobId>) {
    let Some(store) = inner.store.clone() else { return };
    // The two locks in turn, never one inside the other: no other code here
    // takes `rows` under `jobs`.
    let got: Vec<(JobId, u64, Option<u64>)> = inner
        .jobs
        .lock()
        .await
        .iter()
        .filter(|(id, job)| match only {
            Some(only) => **id == only,
            None => job.status.state == JobState::Running,
        })
        // Nothing yet is nothing worth writing, and a restored download that
        // has not looked at its files would overwrite the last good figure.
        .filter(|(_, job)| job.status.downloaded > 0)
        .map(|(id, job)| (*id, job.status.downloaded, job.status.total))
        .collect();
    let rows = inner.rows.lock().await.clone();
    for (id, downloaded, total) in got {
        let Some(row) = rows.get(&id) else { continue };
        if let Err(error) = store.note_progress(*row, downloaded, total) {
            tracing::warn!(%error, "could not record how far a download has got");
        }
    }
}

fn start_progress_writer(inner: Arc<Inner>) {
    // No runtime, nothing running: see `start_stall_watchdog`.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(WRITE_PROGRESS_EVERY);
        loop {
            tick.tick().await;
            write_progress(&inner, None).await;
        }
    });
}

/// How often it is asked whether the machine may go to sleep.
///
/// Windows never sleeps sooner than a minute after the last key, so this is
/// often enough to be in time for a download that has just begun.
const STAY_AWAKE_TICK: std::time::Duration = std::time::Duration::from_secs(10);

/// Keeps the machine from going to sleep under a download, and has it woken
/// for one that is waiting for its hour.
fn start_staying_awake(inner: Arc<Inner>) {
    // No runtime, nothing running: see `start_stall_watchdog`.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut awake = idm_core::win::power::StayAwake::default();
        let mut wake = idm_core::win::power::WakeTimer::default();
        let mut tick = tokio::time::interval(STAY_AWAKE_TICK);
        let mut looked = std::time::SystemTime::now();
        loop {
            tick.tick().await;
            // The clock has gone on without this task, so the machine has
            // been asleep. Whatever the schedule was sleeping on may have
            // been counted from before that, and an unattended machine is
            // given two minutes before it goes back to sleep.
            let now = std::time::SystemTime::now();
            if now.duration_since(looked).is_ok_and(|gap| gap > STAY_AWAKE_TICK * 3) {
                inner.rules_changed.notify_one();
            }
            looked = now;
            if let Err(error) = wake.set(when_to_wake(&inner).await) {
                tracing::warn!(%error, "could not have the machine woken for the schedule");
            }
            let wanted = inner.jobs.lock().await.values().any(JobRecord::keeps_awake);
            if let Err(error) = awake.set(wanted) {
                // Asked again at the next tick. Nothing else depends on it.
                tracing::warn!(%error, "could not tell Windows whether it may sleep");
            }
        }
    });
}

/// When the machine should be woken, if it goes to sleep before then.
///
/// At the end of a window that is holding downloads back, for a download that
/// is held back by nothing else.
async fn when_to_wake(inner: &Inner) -> Option<std::time::SystemTime> {
    if !inner.settings.lock().await.wake_for_schedule {
        return None;
    }
    let (now, second) = crate::schedule::now_to_the_second();
    let minutes = crate::schedule::next_start(now, &inner.rules.lock().await)?;
    let queues = inner.queues.lock().await.clone();
    let waited_for = inner.jobs.lock().await.values().any(|job| {
        job.waiting
            && job.status.state == JobState::Queued
            && job
                .queue
                .and_then(|id| crate::queues::find(&queues, id))
                .is_none_or(|queue| queue.enabled)
    });
    let seconds = u64::from(minutes) * 60 - u64::from(second.min(59));
    waited_for.then(|| std::time::SystemTime::now() + std::time::Duration::from_secs(seconds))
}

fn start_stall_watchdog(inner: Arc<Inner>) {
    // An engine can be built outside a runtime -- the synchronous tests do
    // exactly that to check how a request is vetted, which needs no tasks at
    // all. Spawning unconditionally panics there, so a missing runtime is
    // treated as "nothing to watch" rather than an error. Only those tests:
    // `Engine::new` enters the runtime it is given before it gets here.
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tick.tick().await;

            let stalled: Vec<JobId> = {
                let mut jobs = inner.jobs.lock().await;
                for job in jobs.values_mut().filter(|job| held_by_a_limit(job)) {
                    job.last_progress = std::time::Instant::now();
                }
                jobs.iter().filter(|(_, job)| looks_stalled(job)).map(|(id, _)| *id).collect()
            };

            for id in stalled {
                {
                    // Asked again under the lock that acts on the answer. One
                    // that has moved or finished since must not be marked as
                    // reconnecting.
                    let mut jobs = inner.jobs.lock().await;
                    let Some(job) = jobs.get_mut(&id).filter(|job| looks_stalled(job)) else {
                        continue;
                    };
                    // Stop the spinning task before anything else; it is the
                    // thing that would otherwise keep re-dialling a dead host.
                    if let Some(abort) = job.abort.take() {
                        abort.abort();
                    }
                }
                schedule_retry(&inner, id, Failure::stalled()).await;
            }

            // A torrent gives its place up by being quiet for long enough,
            // which is nothing happening, so nothing else would notice.
            let queue_is_held_up = {
                let jobs = inner.jobs.lock().await;
                jobs.values().any(|job| job.waiting)
                    && jobs.values().any(|job| job.is_a_lonely_torrent())
            };
            if queue_is_held_up {
                pump(Arc::clone(&inner)).await;
            }
        }
    });
}

/// Puts a download into `Reconnecting` and arranges for it to try again.
///
/// This is what makes the network going out a pause rather than a failure.
/// The bytes and the journal are untouched, so when the attempt comes round
/// the download carries on from where it stopped; nothing is re-fetched
/// beyond whatever had not reached the disk.
///
/// The waiting is a task per job rather than one timer over all of them,
/// because there are only ever a handful of downloads and a sleeping task
/// costs nothing. It checks the state again on waking: the user may have
/// paused or cancelled in the meantime, and neither should be overridden by
/// a timer that was already running.
async fn schedule_retry(inner: &Arc<Inner>, id: JobId, failure: Failure) {
    let delay = {
        let mut jobs = inner.jobs.lock().await;
        let Some(job) = jobs.get_mut(&id) else { return };
        job.attempts = job.attempts.saturating_add(1);
        // Reset so the watchdog does not fire again the instant this one
        // starts running, before any bytes have had a chance to arrive.
        job.last_progress = std::time::Instant::now();
        let delay = match failure.busy {
            Some(asked) => busy_delay(job.attempts, asked),
            None => retry_delay(job.attempts),
        };
        job.status.state = JobState::Reconnecting;
        job.status.bytes_per_sec = 0.0;
        job.status.connections = 0;
        job.status.retry_in_secs = Some(delay.as_secs());
        job.status.error = Some(failure.summary.clone());
        job.status.error_kind = Some(failure.kind.code().to_owned());
        job.waiting = false;
        job.abort = None;
        delay
    };

    // Recorded even though the row is not finished: a download waiting to
    // try again is one the user may ask about, and "why" is the question.
    write_state(inner, id, JobState::Reconnecting, Some(outcome_of(&failure))).await;
    // A slot is free while this one waits, so anything queued behind it can
    // get on rather than being held up by a connection that is not there.
    pump(Arc::clone(inner)).await;

    let inner = Arc::clone(inner);
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + delay;
        // Ticks so the window can count down rather than showing a number
        // that sits still for fifteen seconds.
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let mut jobs = inner.jobs.lock().await;
            let Some(job) = jobs.get_mut(&id) else { return };
            if job.status.state != JobState::Reconnecting {
                // Paused, cancelled or resumed by hand while we waited.
                return;
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                job.status.state = JobState::Queued;
                job.status.retry_in_secs = None;
                job.waiting = true;
                break;
            }
            job.status.retry_in_secs = Some(left.as_secs().max(1));
        }
        pump(inner).await;
    });
}

/// How long to wait before trying again, by consecutive failure.
///
/// Backs off so a server refusing everyone is not hammered, but stops at
/// fifteen seconds: this is waiting for a connection to come back, and a
/// laptop rejoining the Wi-Fi should not sit idle for minutes because the
/// failures piled up while it was asleep.
fn retry_delay(attempts: u32) -> std::time::Duration {
    let secs = match attempts {
        0 | 1 => 3,
        2 => 6,
        3 => 10,
        _ => 15,
    };
    std::time::Duration::from_secs(secs)
}

/// How many times a server that says "not now" is asked, about forty minutes
/// from the first to the last.
const BUSY_TRIES: u32 = 12;

/// As [`retry_delay`], for a server that is there and turned us away.
///
/// Doubling, because asking is what it wants less of, and no sooner than it
/// said. Within reason: some say a day, and the person can press Resume.
fn busy_delay(attempts: u32, asked: std::time::Duration) -> std::time::Duration {
    let secs = (5u64 << attempts.saturating_sub(1).min(6)).min(300);
    std::time::Duration::from_secs(secs).max(asked.min(std::time::Duration::from_secs(3600)))
}

/// Whether a busy server has been given its chances.
///
/// A broken page on a server says the same as a server having a bad minute.
/// Going on for ever would leave a download that never admits it is not
/// coming, and a computer that is never switched off after the last one.
async fn has_waited_enough(inner: &Inner, id: JobId, failure: &Failure) -> bool {
    failure.busy.is_some()
        && inner.jobs.lock().await.get(&id).is_some_and(|job| job.attempts >= BUSY_TRIES)
}

/// Has a download introduce itself as the browser it came from.
///
/// A site may tie what it lets through to the browser it let through, the
/// cookies most of all. Anything that is not a plain header is left out: this
/// came from outside, and would stop the download from starting at all.
fn says_who(config: &mut DownloadConfig, user_agent: Option<&str>) {
    if let Some(name) = user_agent
        && !name.is_empty()
        && name.bytes().all(|byte| (b' '..=b'~').contains(&byte))
    {
        config.http.user_agent = name.to_owned();
    }
}

/// Asks the server what a download is called, when the URL cannot say.
///
/// The destination -- folder and filename -- has to be settled before the
/// first byte is written, so it is decided before the download starts, from
/// the URL. That is fine until the URL's last segment is not a name. A CDN
/// that redirects to a signed object ends in a GUID, and a browser hands over
/// the *redirected* address: `c6451f46-4a95-....`, no extension. The file was
/// then saved under that, outside the folder its type belongs in, while the
/// server had said plainly in Content-Disposition that it was a `.zip`.
///
/// So only when the URL gives no usable name, one ranged request is made and
/// its Content-Disposition read. A URL that already ends in `setup.exe` costs
/// nothing and is trusted as before. Any failure -- a slow server, a refusal,
/// no header -- falls back to the URL's own guess, so this can make a name
/// better and cannot make a download fail.
async fn name_from_server(
    request: &DownloadRequest,
    proxy: idm_net::client::ProxyMode,
) -> Option<String> {
    let mut config = idm_net::download::DownloadConfig::new(request.url.clone(), PathBuf::new());
    config.referrer = request.referrer.clone();
    config.cookies = request.cookies.clone();
    says_who(&mut config, request.user_agent.as_deref());
    config.http.proxy = proxy;

    // Bounded: an unresponsive server must not hold up accepting the job.
    let filename = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        idm_net::download::server_filename(&config),
    )
    .await
    .ok()??;
    // The probe falls back to the URL's name; only one with an extension is
    // better than what we already had.
    has_extension(&filename).then_some(filename)
}

/// How big the server says a file is, for telling it from one already here.
async fn size_from_server(
    request: &DownloadRequest,
    proxy: idm_net::client::ProxyMode,
) -> Option<u64> {
    let mut config = DownloadConfig::new(request.url.clone(), PathBuf::new());
    config.referrer = request.referrer.clone();
    config.cookies = request.cookies.clone();
    says_who(&mut config, request.user_agent.as_deref());
    config.http.proxy = proxy;
    // As long as `name_from_server` gives one, and for the same reason.
    tokio::time::timeout(std::time::Duration::from_secs(8), idm_net::download::server_size(&config))
        .await
        .ok()?
}

/// Whether there is a person at the other end of this client who can be asked
/// if they want a second copy.
///
/// A script or a program speaking aria2's language has nobody to ask, and
/// would wait for a download that is never going to start.
fn asks_before_another(client: &ClientInfo) -> bool {
    matches!(
        client.name.as_str(),
        idm_ipc::DESKTOP_CLIENT | idm_ipc::BROWSER_CLIENT | idm_ipc::REMOTE_CLIENT
    )
}

/// Gives up the destination a finished job was holding.
///
/// After it finishes, not before: releasing early would let a second
/// download with the same name start writing the same part file while the
/// first was still using it.
async fn release_claim(inner: &Arc<Inner>, id: JobId) {
    let path = inner.jobs.lock().await.get_mut(&id).and_then(|job| job.claimed.take());
    if let Some(path) = path {
        inner.claimed.lock().await.remove(&path);
    }
}

/// Whether part of this download is on disk, which settles that it is a file.
fn has_begun(config: &DownloadConfig) -> bool {
    config.filename.as_ref().is_some_and(|name| has_part_file(&config.output_dir.join(name)))
}

/// Whether a download to this path left something behind to carry on from.
fn has_part_file(destination: &std::path::Path) -> bool {
    let mut part = destination.as_os_str().to_owned();
    part.push(".idmpart");
    std::path::Path::new(&part).exists()
}

/// Drops what a job no longer needs, now that its task is ending.
///
/// Only one that is over lets go of its row. This used to happen whenever a
/// task ended, the ones ending in a retry or a failure included, and from
/// then on nothing the download did was written down: it could go on to
/// finish and History would still say it had not, and a restart would fetch
/// the whole of it again.
async fn let_go(inner: &Arc<Inner>, id: JobId) {
    let ended = {
        let jobs = inner.jobs.lock().await;
        jobs.get(&id).map(|job| (job.status.state, job.claimed.clone()))
    };
    match ended {
        None | Some((JobState::Completed | JobState::Cancelled, _)) => {
            forget_row(inner, id).await;
            release_claim(inner, id).await;
        }
        // The name is kept for one that has something on disk under it, and
        // given back by one that never got that far: whoever gives up on a
        // dead link and adds a working one wants the file called the same.
        Some((JobState::Failed, Some(path))) if !has_part_file(&path) => {
            release_claim(inner, id).await;
        }
        Some(_) => {}
    }
}

/// What a stored download was, for telling it from whatever its address gives
/// now that the browser's cookies are not sent with it.
///
/// Usually that is a page asking for a sign-in, with nothing about it to say
/// that it is not the file.
fn what_it_was(row: &idm_store::StoredJob) -> Option<idm_net::download::Expected> {
    row.needs_browser_auth.then(|| idm_net::download::Expected {
        size: row.total,
        page: row.mime.as_deref().is_some_and(|kind| kind.contains("html")),
    })
}

/// Said beside the reason a download failed, when it had the browser's
/// cookies once and no longer has.
const BY_BROWSER: &str = "this download was authorised by your browser; start it there again";

/// Whether a failure is one that being signed in might have prevented.
fn is_shut_out(kind: Option<&str>) -> bool {
    use crate::failure::Kind;
    [
        Kind::AuthRequired,
        Kind::HttpForbidden,
        Kind::HttpBadRequest,
        Kind::HttpNotFound,
        Kind::UrlExpired,
        Kind::DownloadUnknownSize,
        Kind::DownloadIntegrity,
    ]
    .iter()
    .any(|shut| kind == Some(shut.code()))
}

/// Deletes a finished file whose download was cancelled at the last moment.
///
/// Whatever was reading it has just been told to stop and may not have let go
/// yet, so it is tried for a while, and out of the way of the answer.
async fn throw_away(file: PathBuf) {
    let gone = |file: &Path| match std::fs::remove_file(file) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(()) => true,
    };
    if gone(&file) {
        return;
    }
    tokio::spawn(async move {
        for wait in [50, 100, 250, 500, 1000, 2000, 5000, 10_000] {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            if gone(&file) {
                return;
            }
        }
        tracing::warn!(path = %file.display(), "could not delete a cancelled download");
    });
}

/// Reserves a destination, as [`Engine::claim_destination`] describes.
async fn claim_destination(inner: &Inner, dir: &Path, filename: &str) -> (String, PathBuf) {
    let mut claimed = inner.claimed.lock().await;
    for attempt in 0..1000u32 {
        let candidate =
            if attempt == 0 { filename.to_owned() } else { numbered(filename, attempt) };
        let path = dir.join(&candidate);
        let part = dir.join(format!("{candidate}.idmpart"));

        if !claimed.contains(&path) && !path.exists() && !part.exists() {
            claimed.insert(path.clone());
            return (candidate, path);
        }
    }

    // A thousand files of the same name is not a case worth more code;
    // the download proceeds and the last one wins, as it did before.
    let path = dir.join(filename);
    (filename.to_owned(), path)
}
/// Records progress from the download's synchronous callback.
///
/// Uses `try_lock` deliberately: progress is advisory, and a checkpoint should
/// never stall because something else is reading the registry.
fn record_progress(inner: &Inner, id: JobId, progress: &Progress) {
    if let Ok(mut jobs) = inner.jobs.try_lock()
        && let Some(record) = jobs.get_mut(&id)
    {
        record.carried_on_to(progress.durable);
        // Zero is "the server never said", and a bar drawn against a total
        // nobody measured would be a lie.
        record.status.total = (progress.total > 0).then_some(progress.total);
        record.status.bytes_per_sec = progress.rate_bps;
        record.status.connections = progress.connections;
    }
}

/// Segments fetched at once for a stream, mirrored from the stream
/// options so the status can say how many requests are in flight.
const STREAM_CONCURRENCY: usize = 8;

/// An ordinary file, through the scheduler.
async fn run_file(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
) -> std::result::Result<Option<u64>, Failure> {
    // A place for the download to say what it decided quietly. Read by a
    // task of its own rather than from the progress callback, because that
    // one only ever gets the job lock on a `try_lock` -- right for a figure
    // that arrives again in two seconds, wrong for something said once.
    let (notes, mut incoming) = tokio::sync::mpsc::unbounded_channel::<String>();
    let notes_inner = Arc::clone(inner);
    let reader = tokio::spawn(async move {
        while let Some(note) = incoming.recv().await {
            let mut jobs = notes_inner.jobs.lock().await;
            if let Some(record) = jobs.get_mut(&id) {
                record.status.note = Some(note);
            }
        }
    });

    let mut config = config.clone();
    config.notes = Some(notes);
    if inner.settings.lock().await.use_every_line {
        config.lines = crate::lines::now().others;
    }

    let mut changes = 0;
    let report = loop {
        let progress_inner = Arc::clone(inner);
        let report = download_with_progress(&config, move |progress: Progress| {
            record_progress(&progress_inner, id, &progress);
        })
        .await;
        // Two versions of one file, which is a site part way through an
        // update, or a network of servers that has not caught up with
        // itself. The two are never mixed. One connection gets one of them.
        if matches!(report, Err(DownloadError::RepresentationChanged)) && changes < 2 {
            changes += 1;
            config.fixed_connections = Some(1);
            if let Some(notes) = &config.notes {
                let _ = notes.send(
                    "The file changed on the server, so this started again over one connection."
                        .to_owned(),
                );
            }
            continue;
        }
        break report;
    };

    // Dropping the config drops the sender, which ends the reader.
    drop(config);
    let _ = reader.await;
    let report = report?;
    // What was said was about how it was going, and it is over. What there is
    // to say of a finished download comes after this.
    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.status.note = None;
    }
    it_made(inner, id, &report.path, report.total).await;

    if report.resumed_bytes > 0 {
        // Worth saying out loud: it is the difference between picking a
        // download up and quietly starting it again from nothing.
        eprintln!(
            "resumed {} after {} bytes already on disk",
            report.path.display(),
            report.resumed_bytes
        );
    }
    Ok(Some(report.total))
}

/// Records byte progress for the transfers that report it as (done, total).
fn record_transfer(inner: &Inner, id: JobId, done: u64, total: Option<u64>) {
    if let Ok(mut jobs) = inner.jobs.try_lock()
        && let Some(record) = jobs.get_mut(&id)
    {
        // As `record_progress`: without it the watchdog would cut off every
        // FTP and SFTP transfer that ran for longer than half a minute.
        record.carried_on_to(done);
        if total.is_some() {
            record.status.total = total;
        }
        // One connection: FTP servers count logins per user, and SFTP's
        // reads are pipelined on one channel.
        record.status.connections = 1;
    }
}

/// A torrent's way through the limit every other download goes through: its
/// own, inside its queue's, inside the one for everything.
struct Gate(idm_net::limiter::Purse);

impl Gate {
    fn new(limiter: Arc<idm_net::limiter::RateLimiter>) -> Self {
        Self(idm_net::limiter::Purse::new(limiter))
    }
}

impl idm_torrent::Gate for Gate {
    fn pass(
        &self,
        bytes: std::num::NonZeroU32,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.take(bytes.get() as usize))
    }
}

/// The BitTorrent session, started on first use.
///
/// Not a field set at construction, so that an app nobody torrents with
/// never opens a listening socket or joins the DHT. The lock is held
/// across the build so two torrents arriving together still share one
/// session.
async fn torrent_session(
    inner: &Arc<Inner>,
) -> std::result::Result<Arc<idm_torrent::Torrents>, Failure> {
    let mut slot = inner.torrents.lock().await;
    if let Some(session) = slot.as_ref() {
        return Ok(Arc::clone(session));
    }

    // Read as the session starts: librqbit takes the port and the trackers
    // when the session is built. Since an
    // idle session is torn down, a change now reaches the next torrent
    // after an idle spell, not only the next run of the app.
    let how = {
        let settings = inner.settings.lock().await;
        idm_torrent::Connectivity {
            port: settings.torrent_port,
            forward_port: settings.torrent_forward_port,
            utp: settings.torrent_utp,
            trackers: settings.torrent_trackers.clone(),
        }
    };
    let gate = Arc::new(Gate::new(Arc::clone(&inner.limiter)));
    let session =
        idm_torrent::Torrents::start(&idm_ipc::state_dir(), inner.output_dir.clone(), &how, gate)
            .await
            .map(Arc::new)
            .map_err(Failure::from_transport)?;

    sweep_old_torrents(inner, &session).await;

    *slot = Some(Arc::clone(&session));
    Ok(session)
}

/// Forgets torrents in the engine's resume folder that no download claims.
///
/// Starting a session re-adds everything librqbit ever wrote down, so
/// without this every torrent ever finished is announced to trackers and the
/// DHT and given peer slots, on every launch, for ever. The claim is the
/// info hash recorded on the job when its metadata arrived.
///
/// A row that has not recorded one yet is not simply skipped. Most never
/// will on their own: the hash is written when a torrent's metadata arrives,
/// so one somebody paused last week records nothing until they resume it,
/// and a database upgraded from before the column has none at all. Waiting
/// for them would mean the sweep never ran. So the address is asked
/// instead -- a magnet carries its hash, and a `.torrent` on disk is the
/// metadata -- which costs a file read and no network.
///
/// If even that fails to place a download in flight, the sweep stands down
/// for this launch rather than guessing. Forgetting a torrent somebody is
/// half way through costs a full re-hash of what is already on disk, and
/// one more launch of the old behaviour is much the cheaper mistake.
async fn sweep_old_torrents(inner: &Arc<Inner>, session: &idm_torrent::Torrents) {
    let Some(store) = inner.store.clone() else { return };
    let Ok(rows) = store.jobs_to_restore() else { return };

    let mut claimed = std::collections::HashSet::new();
    for row in &rows {
        if let Some(hash) = &row.torrent_hash {
            claimed.insert(hash.to_ascii_lowercase());
            continue;
        }
        let Some(source) = idm_torrent::Source::parse(&row.url) else { continue };
        match session.hash_of(&source).await {
            Some(hash) => {
                claimed.insert(hash.to_ascii_lowercase());
                // Worth keeping: the next sweep then costs nothing for this
                // row, and the window has it too.
                if let Err(error) = store.set_torrent_hash(row.id, &hash) {
                    tracing::warn!(%error, "could not record which torrent a job is");
                }
            }
            // One that failed without ever learning its own hash never got as
            // far as having anything to forget, and must not hold this up
            // for as long as it sits on the list.
            None if row.state == idm_store::JobState::Failed => {}
            None => {
                tracing::info!(
                    job = row.id,
                    "not tidying old torrents yet: cannot tell which torrent a download in \
                     flight is holding"
                );
                return;
            }
        }
    }

    match session.forget_unclaimed(&claimed).await {
        Ok(0) => {}
        Ok(forgotten) => tracing::info!(forgotten, "forgot torrents no download claims"),
        Err(error) => tracing::warn!(%error, "could not tidy the old torrents"),
    }
}

/// How long an idle BitTorrent session lingers before it is put away.
///
/// Long enough that a batch of torrents added one after another reuses
/// one session; short enough that finishing a torrent does not leave the
/// app on the DHT for the rest of the day.
const TORRENT_LINGER: std::time::Duration = std::time::Duration::from_secs(60);

/// Holds the session open for one `run_torrent`, however that task ends.
///
/// A guard rather than calls at the exits, because pause and cancel end
/// the task by aborting it: no exit line ever runs, but the drop does.
struct TorrentUse(Arc<Inner>);

impl TorrentUse {
    fn begin(inner: &Arc<Inner>) -> Self {
        inner.torrent_users.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(inner))
    }
}

impl Drop for TorrentUse {
    fn drop(&mut self) {
        self.0.torrent_users.fetch_sub(1, Ordering::SeqCst);
        stop_torrents_when_idle(&self.0);
    }
}

/// Puts the BitTorrent stack away once nothing has used it for a while.
///
/// A grace period after the last user leaves, then — if no task is running
/// and no torrent is live, a paused one included, since it lives *in* the
/// session — the session is taken out and stopped: the listening socket
/// closes, the DHT node leaves, and librqbit writes its resume data. The
/// next torrent simply builds a fresh session.
///
/// The users check happens under the slot's lock, and a new task counts
/// itself in before asking for the session: whichever side gets the lock
/// first, a session is never stopped under someone who was handed it.
fn stop_torrents_when_idle(inner: &Arc<Inner>) {
    let inner = Arc::clone(inner);
    tokio::spawn(async move {
        tokio::time::sleep(TORRENT_LINGER).await;
        let mut slot = inner.torrents.lock().await;
        if inner.torrent_users.load(Ordering::SeqCst) != 0 {
            return;
        }
        if !inner.live_torrents.lock().await.is_empty() {
            return;
        }
        if let Some(session) = slot.take() {
            session.stop().await;
            tracing::debug!("stopped the idle BitTorrent session");
        }
    });
}

/// How often a running torrent's statistics are read.
///
/// Slower than the window's own refresh. There is nothing here to interpolate
/// and a torrent's rate is already an average over seconds, so polling faster
/// would only cost locks.
const TORRENT_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// A torrent, from a magnet link or a `.torrent`.
///
/// Unlike every other driver here this one does not fetch anything itself: it
/// hands the address to librqbit's session and then watches. The loop exists
/// for progress, not for transfer.
async fn run_torrent(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
    source: idm_torrent::Source,
) -> std::result::Result<Option<u64>, Failure> {
    let _using = TorrentUse::begin(inner);
    // A torrent this job already has is one that was paused: librqbit kept
    // it, along with the record of which pieces are verified, so resuming is
    // unpausing rather than adding it again. Adding again would throw that
    // record away and re-check the files on disk.
    let existing = inner.live_torrents.lock().await.get(&id).cloned();
    let torrent = match existing {
        Some(torrent) => {
            torrent.resume().await.map_err(Failure::from_transport)?;
            torrent
        }
        None => {
            let session = torrent_session(inner).await?;
            let known = match row_of(inner, id).await {
                Some((store, row)) => {
                    store.job(row).ok().flatten().and_then(|row| row.torrent_hash)
                }
                None => None,
            }
            .or_else(|| source.declared_hash());

            // Read before it is started, so the destination can be settled
            // before the first byte -- the same rule every other download
            // here follows. For a magnet this is a swarm lookup and the job
            // sits in `Preparing` while it happens; starting from the
            // listing costs no second lookup.
            let held = match &known {
                Some(hash) => session.inspect_held(hash).await,
                None => None,
            };
            let listing = match (held, &source) {
                (Some(held), source) => held.with_web_seeds_of(source),
                // Asked for as any other file at that address would be. The
                // library sends no cookies, no password and goes round the
                // proxy, and a tracker's links are mostly behind a sign-in.
                (None, idm_torrent::Source::Metadata(_)) => {
                    const MOST: usize = 64 << 20;
                    let bytes = idm_net::download::small_file(config, MOST).await?;
                    session.inspect_bytes(bytes.into()).await.map_err(|error| {
                        let mut failure = Failure::from_tool(&error);
                        failure.summary = "That link did not lead to a torrent".into();
                        failure
                    })?
                }
                // It is there or it is not, and is a torrent or is not.
                (None, idm_torrent::Source::File(_)) => {
                    session.inspect(&source).await.map_err(Failure::from_tool)?
                }
                (None, idm_torrent::Source::Magnet(_)) => {
                    session.inspect(&source).await.map_err(Failure::from_transport)?
                }
            };
            if let Some(other) = already_fetching(inner, id, &listing.info_hash).await {
                return Err(Failure::from_tool(format!(
                    "This torrent is already here, as {other}"
                )));
            }
            let output_dir = place_torrent(inner, config, &listing).await?;

            // The metadata is the first moment anyone could be asked, and
            // the last moment the answer is free: once a piece has been
            // fetched, unpicking it is a deletion rather than a choice.
            let chosen = settle_files(inner, id, &listing).await?;

            let limiter =
                config.fetch.limiter.clone().unwrap_or_else(|| Arc::clone(&inner.limiter));
            adopt_torrent_destination(inner, id, &listing, &output_dir).await;
            // In a task of its own, because this one ends wherever it is when
            // somebody presses Pause. Ended in the middle of this, the torrent
            // ran on in the session with no row that knew of it.
            let inner = Arc::clone(inner);
            let starting = tokio::spawn(async move {
                let folder = folder_for(&listing, &output_dir);
                let gate = Arc::new(Gate::new(limiter));
                let torrent = session
                    .start_listed(&listing, &folder, chosen.as_deref(), gate)
                    .await
                    .map_err(|error| Failure::from_torrent(&error.to_string()))?;
                let torrent = Arc::new(torrent);
                inner.live_torrents.lock().await.insert(id, Arc::clone(&torrent));
                let state = inner.jobs.lock().await.get(&id).map(|job| job.status.state);
                match state {
                    Some(JobState::Running) => {}
                    Some(JobState::Cancelled) | None => {
                        inner.live_torrents.lock().await.remove(&id);
                        let _ = torrent.remove(false).await;
                    }
                    Some(_) => {
                        let _ = torrent.pause().await;
                    }
                }
                Ok::<_, Failure>(torrent)
            });
            starting.await.map_err(Failure::from_transport)??
        }
    };

    let mut ticker = tokio::time::interval(TORRENT_POLL);

    loop {
        ticker.tick().await;

        let progress = torrent.progress();
        record_torrent(inner, id, &progress);

        match &progress.phase {
            idm_torrent::Phase::Finished => {
                // Unasked is the operative word. Without the setting this
                // still stops talking to peers the moment it is done; with
                // it, the asking has happened and seeding is what was asked
                // for.
                if seeding_wanted(inner).await {
                    begin_seeding(inner, id, Arc::clone(&torrent), progress.total).await;
                } else {
                    torrent.stop_seeding().await;
                    inner.live_torrents.lock().await.remove(&id);
                }
                return Ok(progress.total);
            }
            idm_torrent::Phase::Failed(reason) => {
                inner.live_torrents.lock().await.remove(&id);
                return Err(Failure::from_torrent(reason));
            }
            // Held paused from before a restart: librqbit put it back the way
            // it left it, and asking for the torrent again does not start it.
            // Only while the job itself is running, since pausing sets that
            // first and this must not undo somebody's Pause.
            idm_torrent::Phase::Paused => {
                let wanted = inner
                    .jobs
                    .lock()
                    .await
                    .get(&id)
                    .is_some_and(|job| job.status.state == JobState::Running);
                if wanted && let Err(error) = torrent.resume().await {
                    tracing::warn!(%error, "could not start a torrent that was held paused");
                }
            }
            // `Preparing` is fetching metadata or checking files on disk,
            // which is no reason to stop watching.
            _ => {}
        }
    }
}

/// What another row calls this torrent, if one has it going already.
///
/// The session holds a torrent once, however it was asked for: as a magnet
/// and as a file it is the same one. Two rows sharing it would each stop it
/// for the other.
async fn already_fetching(inner: &Inner, id: JobId, info_hash: &str) -> Option<String> {
    let other = inner
        .live_torrents
        .lock()
        .await
        .iter()
        .find(|(other, torrent)| **other != id && torrent.info_hash() == info_hash)
        .map(|(other, _)| *other)?;
    Some(inner.jobs.lock().await.get(&other)?.status.filename.clone())
}

/// How often a seeding torrent is looked in on.
///
/// Slower than a download's poll: nothing here is being waited for, and the
/// numbers it refreshes are a count of peers and a total given away.
const SEED_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a finished torrent should keep giving its bytes away.
async fn seeding_wanted(inner: &Arc<Inner>) -> bool {
    inner.settings.lock().await.seed_after_download
}

/// Keeps a finished torrent in the swarm until a target is reached.
///
/// Spawned rather than awaited, and that is the whole shape of it: the
/// download is over, so `finish` must run now and the job must become
/// `Completed` now. Seeding is an activity after the outcome, watched by a
/// task of its own.
async fn begin_seeding(
    inner: &Arc<Inner>,
    id: JobId,
    torrent: Arc<idm_torrent::Torrent>,
    total: Option<u64>,
) {
    let owned = Arc::clone(inner);
    // Held until it is written down, so that the task finds itself there: a
    // torrent not yet known to be seeding was given no limit.
    let mut seeders = inner.seeders.lock().await;
    let watching = tokio::spawn(async move {
        let inner = owned;
        // Taken inside the task, before `run_torrent`'s own guard drops, so
        // the count never reaches zero in between and the session is not
        // torn down underneath a torrent that is still in the swarm.
        let _using = TorrentUse::begin(&inner);

        let started = tokio::time::Instant::now();
        let mut ticker = tokio::time::interval(SEED_POLL);

        loop {
            ticker.tick().await;
            // Every time round, so that changing a target reaches a torrent
            // already seeding -- which is the one somebody changing it is
            // looking at -- and switching seeding off stops it.
            let settings = inner.settings.lock().await.clone();
            if !settings.seed_after_download {
                break;
            }
            // And because whether anything is still downloading changes with
            // every torrent begun, paused or finished beside this one.
            apply_upload_limit(&inner).await;
            let progress = torrent.progress();
            record_torrent(&inner, id, &progress);

            if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
                let view = record.status.torrent.get_or_insert_with(Default::default);
                view.seeding = true;
                view.seed_stops_in_secs = (settings.seed_minutes > 0).then(|| {
                    let whole = std::time::Duration::from_secs(settings.seed_minutes * 60);
                    whole.saturating_sub(started.elapsed()).as_secs()
                });
            }

            // Whole-session upload against the torrent's size, which is
            // what every torrent client means by a share ratio.
            let shared_enough = match (settings.seed_ratio_percent, total) {
                (0, _) | (_, None) => false,
                (target, Some(size)) if size > 0 => {
                    progress.uploaded as u128 * 100 >= size as u128 * target as u128
                }
                _ => false,
            };
            let long_enough = settings.seed_minutes > 0
                && started.elapsed() >= std::time::Duration::from_secs(settings.seed_minutes * 60);

            if shared_enough || long_enough {
                break;
            }
        }

        torrent.stop_seeding().await;
        settle_seeding(&inner, id).await;
    });

    seeders.insert(id, watching.abort_handle());
}

/// Takes a torrent out of the swarm's books, however it got there.
async fn settle_seeding(inner: &Arc<Inner>, id: JobId) {
    inner.seeders.lock().await.remove(&id);
    inner.live_torrents.lock().await.remove(&id);
    if let Some(record) = inner.jobs.lock().await.get_mut(&id)
        && let Some(view) = record.status.torrent.as_mut()
    {
        view.seeding = false;
        view.seed_stops_in_secs = None;
    }
    apply_upload_limit(inner).await;
}

/// Sets the session's upload ceiling to suit what it is currently doing.
///
/// One limit covers every torrent, because librqbit keeps rate limits on
/// the session. It is lifted entirely while anything is still downloading:
/// BitTorrent gives back in proportion to what it receives, so throttling
/// the upload mid-download throttles the download. One that is paused is not
/// downloading. Once everything left is seeding there is nothing to slow
/// down, and the limit is somebody's connection handed back to them.
async fn apply_upload_limit(inner: &Arc<Inner>) {
    let Some(session) = inner.torrents.lock().await.clone() else {
        return;
    };
    let seeding_only = {
        let seeders = inner.seeders.lock().await;
        let jobs = inner.jobs.lock().await;
        !seeders.is_empty()
            && !jobs.iter().any(|(id, job)| {
                job.status.torrent.is_some()
                    && job.status.state == JobState::Running
                    && !seeders.contains_key(id)
            })
    };
    let limit =
        if seeding_only { inner.settings.lock().await.seed_upload_limit_bytes_per_sec } else { 0 };
    session.set_upload_limit(limit);
}

/// The file choice stored against a job, if it parses.
///
/// A list that does not parse is treated as no choice at all rather than as
/// an error: the row may have been written by a newer version, and refusing
/// to restore a download over it would be a worse answer than asking again.
fn chosen_files(stored: Option<&str>) -> Option<Vec<usize>> {
    serde_json::from_str(stored?).ok()
}

/// How long a torrent waits to be told which of its files to fetch.
///
/// Bounded, and not generously, because waiting is not free: the job is
/// holding the librqbit session open, and that session is a DHT node and a
/// listening socket. An hour of that so somebody can come back from lunch
/// is a worse trade than asking them to press the button again.
const PICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Settles which files of a torrent to fetch, asking if nobody has said.
///
/// Returns `None` for the whole torrent, which is both the single-file case
/// and what a choice of everything amounts to.
///
/// Running out of patience is deliberately **not** "take the lot". A torrent
/// nobody answered for could be a hundred gigabytes of files somebody was
/// about to untick, and starting that because a dialog went unread is the
/// one outcome worth avoiding. The job fails with something to act on, and
/// starting it again asks again.
async fn settle_files(
    inner: &Arc<Inner>,
    id: JobId,
    listing: &idm_torrent::Listing,
) -> std::result::Result<Option<Vec<usize>>, Failure> {
    // Everything that is not padding; padding is nobody's to choose and
    // keeps its index so the numbers still line up. See `ListedFile`.
    let offerable: Vec<&idm_torrent::ListedFile> =
        listing.files.iter().filter(|file| !file.padding).collect();

    // Already answered -- on a previous run, before a restart.
    let answered = inner.jobs.lock().await.get(&id).and_then(|job| job.torrent_files.clone());
    // Nothing to choose between, or already chosen. The list is recorded
    // either way: it is what the files pane is drawn from.
    if answered.is_some() || offerable.len() < 2 {
        publish_files(inner, id, listing, false).await;
        return Ok(answered);
    }

    let (tell, told) = tokio::sync::oneshot::channel();
    inner.pickers.lock().await.insert(id, tell);
    publish_files(inner, id, listing, true).await;

    let answer = tokio::time::timeout(PICK_TIMEOUT, told).await;

    inner.pickers.lock().await.remove(&id);
    publish_files(inner, id, listing, false).await;

    match answer {
        Ok(Ok(chosen)) => Ok(Some(chosen)),
        // Dropped: the job was cancelled or the engine is going down, and
        // either way nothing should start.
        Ok(Err(_)) => Err(Failure::unanswered("the download was stopped before it began")),
        Err(_) => {
            Err(Failure::unanswered("nobody chose which files to fetch; start it again to choose"))
        }
    }
}

/// Puts a torrent's file list where the window can show it.
async fn publish_files(
    inner: &Arc<Inner>,
    id: JobId,
    listing: &idm_torrent::Listing,
    choosing: bool,
) {
    let chosen_now: Option<Vec<usize>> =
        inner.jobs.lock().await.get(&id).and_then(|job| job.torrent_files.clone());

    let mut jobs = inner.jobs.lock().await;
    let Some(record) = jobs.get_mut(&id) else {
        return;
    };
    record.picking = choosing;
    record.pick_by = choosing.then(|| std::time::Instant::now() + PICK_TIMEOUT);
    let view = record.status.torrent.get_or_insert_with(Default::default);
    view.choosing = choosing;
    view.file_count = listing.files.iter().filter(|file| !file.padding).count();
    view.files = listing
        .files
        .iter()
        .map(|file| idm_ipc::TorrentFile {
            index: file.index,
            path: file.path.clone(),
            length: file.length,
            padding: file.padding,
            // What was chosen; failing that what the link suggested, while
            // the question is open; failing that everything, which is what
            // starting without being asked would have done.
            chosen: chosen_now
                .as_ref()
                .or(listing.suggested.as_ref().filter(|_| choosing))
                .is_none_or(|chosen| chosen.contains(&file.index)),
            downloaded: 0,
        })
        .collect();
}

/// Which folder a torrent's files belong in.
///
/// The category question, asked at the only moment it can be answered: after
/// the metadata and before the first write. Judged by the largest file in the
/// torrent, because the torrent's own name is a folder name with no extension
/// and the smallest file is some subtitles.
async fn place_torrent(
    inner: &Arc<Inner>,
    config: &DownloadConfig,
    listing: &idm_torrent::Listing,
) -> std::result::Result<PathBuf, Failure> {
    // Read now rather than remembered from when the job was queued, which may
    // have been before the setting was last changed.
    if !inner.settings.lock().await.sort_into_folders {
        return Ok(config.output_dir.clone());
    }

    // A job being restarted already has its category in the folder it was
    // given, and joining another one would make `Downloads/Video/Video`.
    let base = base_of(&config.output_dir);
    let name = listing.principal_file.as_deref().unwrap_or(&listing.name);
    let Some(category) = crate::category::category_for(name) else {
        return Ok(base);
    };

    let chosen = base.join(category);
    // Created here, because librqbit is about to be told to write into it and
    // would fail less clearly.
    std::fs::create_dir_all(&chosen).map_err(|error| Failure::from(DownloadError::Io(error)))?;
    Ok(chosen)
}

/// Where a torrent's own files go, inside the folder chosen for it.
///
/// A folder of its own for anything that is more than one bare file. Until
/// 0.5.0 there was none, so a season of episodes was poured loose into the
/// Video folder among everything else there -- and the row, which has always
/// said the torrent is called after its folder, pointed Open folder at one
/// that did not exist.
fn folder_for(listing: &idm_torrent::Listing, dir: &Path) -> PathBuf {
    if listing.is_one_file() {
        return dir.to_owned();
    }
    // The same name the row is given, so the two agree about where it is.
    sanitise_filename(&listing.name).map_or_else(|| dir.to_owned(), |name| dir.join(name))
}

/// A download folder with any category folder taken back off.
///
/// So that placing a torrent is idempotent: a job resumed from its stored row
/// arrives with the folder it was already given, and this is what makes
/// deciding again produce the same answer rather than a deeper one.
fn base_of(dir: &Path) -> PathBuf {
    let is_category = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| crate::category::all_categories().contains(&name));

    match (is_category, dir.parent()) {
        (true, Some(parent)) => parent.to_owned(),
        _ => dir.to_owned(),
    }
}

/// Records what a torrent turned out to be: its name, and where it went.
///
/// In the list and in the stored row. Without this the history would keep the
/// placeholder -- an info hash -- for good, and Open folder would point at
/// the folder the job was queued with rather than the one it was placed in.
async fn adopt_torrent_destination(
    inner: &Arc<Inner>,
    id: JobId,
    listing: &idm_torrent::Listing,
    dir: &Path,
) {
    let Some(name) = sanitise_filename(&listing.name) else { return };
    let dir = dir.display().to_string();

    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.status.filename = name.clone();
        record.status.output_dir = dir.clone();
    }

    if let Some((store, row)) = row_of(inner, id).await {
        if let Err(error) = store.set_job_destination(row, &name, &dir) {
            tracing::warn!(%error, "could not record where a torrent went");
        }
        // Written in the same breath as the name, because this is the same
        // moment: the metadata has arrived, so both are known at once and
        // neither is known before. It is what lets the startup sweep tell
        // the torrents still wanted from the ones nothing points at any
        // more; a job that never records one simply claims nothing, and
        // the worst that costs is one torrent re-added.
        if let Err(error) = store.set_torrent_hash(row, &listing.info_hash) {
            tracing::warn!(%error, "could not record which torrent a job is");
        }
    }
}

/// A torrent's statistics, in the fields the window already draws.
fn record_torrent(inner: &Inner, id: JobId, progress: &idm_torrent::Progress) {
    if let Ok(mut jobs) = inner.jobs.try_lock()
        && let Some(record) = jobs.get_mut(&id)
    {
        // Verified bytes arriving is progress, and says so, exactly as the
        // HTTP side does when bytes reach the disk. Until 0.4.0 this was
        // missing and `last_progress` stayed at whatever the job was born
        // with, so every consumer of it was reading a figure that had
        // nothing to do with the torrent -- the stall watchdog loudest of
        // all. The watchdog now leaves torrents alone regardless, but a
        // timestamp called "when bytes last landed" should mean that.
        //
        // While it is checking the disk, though, the figure is how far the
        // check has read, not what it found there. A magnet that had fetched
        // nothing said 100% the moment its name arrived, because an empty file
        // is quick to read to the end. What was known before it began stands
        // until there is an answer.
        if progress.phase != idm_torrent::Phase::Preparing {
            record.carried_on_to(progress.downloaded);
        }
        if progress.total.is_some() {
            record.status.total = progress.total;
        }
        record.status.bytes_per_sec = progress.bytes_per_sec;
        // Peers, which is not the same quantity as everywhere else on this
        // field: nothing here chose the number. The swarm did.
        record.status.connections = progress.peers;

        // Whatever the torrent side already says stays said. `seeding`,
        // `choosing` and the file list are decided elsewhere and on their
        // own schedule, so this writes only the numbers the swarm supplies
        // and leaves the rest of the view alone.
        let view = record.status.torrent.get_or_insert_with(Default::default);
        view.uploaded = progress.uploaded;
        view.upload_bytes_per_sec = progress.upload_bytes_per_sec;
        view.seeders = progress.seeders;
        view.leechers = progress.leechers;
        view.known = progress.known;
        view.connecting = progress.connecting;
        view.eta_secs = progress.eta.map(|left| left.as_secs());
        // Lined up by index, padding and all. A list of another length is
        // the empty one librqbit gives while it is checking: not a report
        // that everything has gone, so the last figures stand.
        if progress.file_progress.len() == view.files.len() {
            for (file, downloaded) in view.files.iter_mut().zip(&progress.file_progress) {
                file.downloaded = *downloaded;
            }
        }
    }
}

/// FTP or FTPS. Credentials, if any, come from the address; otherwise the
/// login is anonymous, which is what a bare ftp:// means.
async fn run_ftp(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
) -> std::result::Result<Option<u64>, Failure> {
    let mut options = idm_net::ftp::FtpOptions::new(config.output_dir.clone());
    options.filename = config.filename.clone();
    options.limiter = config.fetch.limiter.clone();
    options.place = Arc::clone(&config.place);

    let progress_inner = Arc::clone(inner);
    let report = idm_net::ftp::download(&config.url, &options, move |done, total| {
        record_transfer(&progress_inner, id, done, total);
    })
    .await
    .map_err(|error| Failure::from_cause(&error, error.cause()))?;
    it_made(inner, id, &report.path, report.bytes).await;
    Ok(Some(report.bytes))
}

/// SFTP. There is nobody to type a password into, so this authenticates the
/// way `ssh` does by default — with the keys in ~/.ssh — and checks the host
/// against known_hosts, refusing one it has not seen.
async fn run_sftp(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
) -> std::result::Result<Option<u64>, Failure> {
    let mut options = idm_net::sftp::SftpOptions::new(config.output_dir.clone());
    options.filename = config.filename.clone();
    options.limiter = config.fetch.limiter.clone();
    options.place = Arc::clone(&config.place);
    options.use_default_identities = true;

    let progress_inner = Arc::clone(inner);
    let report = idm_net::sftp::download(&config.url, &options, move |done, total| {
        record_transfer(&progress_inner, id, done, total);
    })
    .await
    .map_err(|error| Failure::from_cause(&error, error.cause()))?;
    it_made(inner, id, &report.path, report.bytes).await;
    Ok(Some(report.bytes))
}

/// A stream: manifest, rendition, segments, one file.
///
/// Progress is counted in segments rather than in a total that is not known
/// until the last one arrives. The job's byte count still moves, so the
/// window shows something advancing, but its total stays unset rather than
/// being invented from a guess at the segment size.
/// Whether a failed download is the kind yt-dlp might rescue.
///
/// One failure and one scheme, deliberately narrow. "No length, nothing to
/// fetch in parallel" is what a video page produces and is not what a
/// server being down, a 404, or a full disk produces -- none of which
/// yt-dlp would improve, and all of which it would slow down by being
/// asked. The scheme matters because yt-dlp speaks http and this engine
/// also accepts ftp, sftp, magnet and file addresses it has its own
/// answers for.
fn worth_asking_yt_dlp(kind: crate::failure::Kind, url: &str) -> bool {
    kind == crate::failure::Kind::DownloadUnknownSize
        && (url.starts_with("http://") || url.starts_with("https://"))
}

/// Whether to ask yt-dlp about an address before keeping a copy of the page.
///
/// Only when it is here to be asked, which is looked at and not run: this is
/// on the path of every download. And not for an address that ends in the
/// name of a page, which is somebody asking for that page.
fn pages_are_videos(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://"))
        && !matches!(
            name_from_url(url).rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).as_deref(),
            Some("html" | "htm" | "xhtml" | "mht" | "mhtml")
        )
        && idm_media::sidecar::find(idm_media::sidecar::Tool::YtDlp, Some(&crate::sidecars::dir()))
            .is_some()
}

/// What a download is called when nobody has said: the end of its address.
fn name_from_url(url: &str) -> String {
    filename_from_url(url).unwrap_or_else(|| "download.bin".to_owned())
}

/// Whether the end of an address is worth calling a file.
///
/// `download.php?id=7` is the program that sends the file.
fn names_a_file(url: &str) -> bool {
    filename_from_url(url).is_some_and(|name| says_what_it_is(&name))
}

/// Whether a download's name is only the end of its address, with or without
/// the counter that keeps two of them apart.
fn named_after_address(name: &str, url: &str) -> bool {
    let from_url = name_from_url(url);
    let counted =
        |attempt: &str| attempt.parse().is_ok_and(|attempt| numbered(&from_url, attempt) == name);
    name == from_url
        || name
            .rsplit_once(" (")
            .and_then(|(_, rest)| rest.split_once(')'))
            .is_some_and(|(attempt, _)| counted(attempt))
}

/// Fetches the video a page is about, with yt-dlp.
///
/// `Err(None)` means yt-dlp is not installed, which is not its failure and
/// must not replace the refusal the ordinary path already gave.
async fn run_video(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
) -> std::result::Result<Option<u64>, Option<Failure>> {
    let tools = crate::sidecars::dir();
    let program = match crate::video::find(&tools) {
        Ok(program) => program,
        Err(crate::video::VideoError::Missing(_)) => return Err(None),
        Err(error) => return Err(Some(Failure::from_tool(error))),
    };
    // One address must not quietly become ninety downloads, nor one row that
    // stands for them all.
    if crate::video::is_only_a_list(&config.url) {
        return Err(Some(Failure::from_tool(
            "A list of videos, not one. Paste its address in the box and press Get playlist to \
             choose from it.",
        )));
    }

    let (quality, sorted, subtitles) = {
        let settings = inner.settings.lock().await;
        (settings.video_quality, settings.sort_into_folders, settings.video_subtitles.clone())
    };
    let ffmpeg = idm_media::sidecar::find(idm_media::sidecar::Tool::Ffmpeg, Some(&tools));
    let (address, part) = crate::video::part_of(&config.url);
    if part.is_some() && ffmpeg.is_none() {
        return Err(Some(Failure::from_tool(
            "Taking part of a video needs ffmpeg: get it in Settings, Video tools.",
        )));
    }
    let mp3 = quality == idm_ipc::protocol::VideoQuality::Mp3;
    // Before the sound is fetched, not after.
    if mp3 && ffmpeg.is_none() {
        return Err(Some(Failure::from_tool(
            "Making an MP3 needs ffmpeg: get it in Settings, Video tools.",
        )));
    }
    // Not sorted when it was queued, because "watch" is not a kind of file.
    let output_dir = if sorted {
        let kind = match quality {
            idm_ipc::protocol::VideoQuality::AudioOnly | idm_ipc::protocol::VideoQuality::Mp3 => {
                "a.m4a"
            }
            _ => "a.mp4",
        };
        let base = base_of(&config.output_dir);
        crate::category::category_for(kind).map_or(base.clone(), |folder| base.join(folder))
    } else {
        config.output_dir.clone()
    };

    let mut wanted = crate::video::Wanted {
        url: address.to_owned(),
        output_dir,
        // Only a name somebody chose. The one the download was queued under
        // is the end of the page's address when nobody did, and holding
        // yt-dlp to it saved every YouTube video as `watch.mp4`.
        filename: config.filename.clone().filter(|name| !named_after_address(name, &config.url)),
        // The page is what yt-dlp has to read, and these are what made the
        // page readable. The engine has had both all along; this path threw
        // them away, so a video behind a sign-in failed with whatever the
        // site shows a stranger.
        referrer: config.referrer.clone(),
        cookies: config.cookies.clone(),
        // The person's choice, turned into yt-dlp's format language here
        // rather than in the protocol: what "720p" means to yt-dlp is this
        // module's business, and what the person asked for is the
        // protocol's.
        format: crate::video::selector(quality),
        mp3,
        subtitles,
        // Resolved by this engine's own search, which prefers a trusted
        // copy over whatever is on PATH, rather than leaving yt-dlp to the
        // reverse precedence.
        ffmpeg,
        deno: crate::video::find_deno(&tools),
        proxy: None,
        part,
        limit_bps: 0,
    };
    // Alive until the fetch is over, which is as long as this function runs.
    let relay = connect_video(&mut wanted, config).await;
    // Through a proxy of the machine's own the bytes pass this program by.
    let uncounted = relay.is_none().then(|| inner.limiter.clone());
    // ffmpeg does the fetching then, and is not heard from until it is done.
    // What comes through here is what there is to show.
    let _watching = relay.as_ref().filter(|_| part.is_some()).map(|relay| {
        let (inner, brought) = (Arc::clone(inner), relay.brought());
        let mut watching = tokio::task::JoinSet::new();
        watching.spawn(async move {
            let mut before = 0;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let now = brought.load(Ordering::Relaxed);
                if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
                    record.moved_to(now);
                    record.status.bytes_per_sec = now.saturating_sub(before) as f64;
                    record.status.connections = 1;
                }
                before = now;
            }
        });
        watching
    });
    let mut counted = 0;

    let began = std::time::SystemTime::now();
    let name_inner = Arc::clone(inner);
    let name_dir = wanted.output_dir.clone();
    let progress_inner = Arc::clone(inner);
    let fetched = crate::video::fetch_with(
        &program,
        &wanted,
        move |progress| {
            if let Some(limiter) = &uncounted {
                limiter.note(progress.downloaded.saturating_sub(counted));
                counted = counted.max(progress.downloaded);
            }
            if let Ok(mut jobs) = progress_inner.jobs.try_lock()
                && let Some(record) = jobs.get_mut(&id)
            {
                record.moved_to(progress.downloaded);
                record.status.bytes_per_sec = progress.speed.unwrap_or(0) as f64;
                // Only when it is known. A live stream has no size, and a
                // bar drawn against a total nobody measured is a lie that
                // reaches 100% and keeps going.
                if let Some(total) = progress.total {
                    record.status.total = Some(total);
                }
                record.status.connections = 1;
            }
        },
        move |name| {
            if let Ok(mut jobs) = name_inner.jobs.try_lock()
                && let Some(record) = jobs.get_mut(&id)
            {
                record.status.filename = name.to_owned();
                record.video_at = Some(name_dir.join(name));
            }
        },
    )
    .await
    // Not `from_transport`: yt-dlp refusing an address is a verdict, not a
    // blip, and retrying it respawns the whole program every few seconds
    // to be told the same thing.
    .map_err(|error| Some(Failure::from_tool(error)))?;

    // The name comes from the video's title, so the one guessed from the
    // address at enqueue is wrong by the time this finishes -- and it is
    // the name every later step uses to find the file.
    went_to(inner, id, &fetched.path, fetched.bytes).await;
    // yt-dlp says where the video is, and not whether it was there before.
    let is_new = std::fs::metadata(&fetched.path)
        .and_then(|file| file.created())
        .is_ok_and(|created| created >= began);
    if is_new && let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.made = Some(fetched.path.clone());
    }
    Ok(Some(fetched.bytes))
}

/// Decides how yt-dlp reaches the site, so that the speed limits and the
/// proxy setting both hold for it.
///
/// Through this program where it can, since that is the only way a limit can
/// be shared, or changed half way, and on from here through the person's own
/// proxy if they have set one. A machine with a proxy of its own keeps that,
/// and yt-dlp is told a rate as it starts.
async fn connect_video(
    wanted: &mut crate::video::Wanted,
    config: &DownloadConfig,
) -> Option<crate::relay::Relay> {
    use idm_net::client::ProxyMode;

    let limiter = &config.fetch.limiter;
    let (ours, via) = match &config.http.proxy {
        ProxyMode::Direct => (true, None),
        ProxyMode::System => (!crate::proxy::machine_has_one(), None),
        ProxyMode::Manual(address) => {
            // Should the way through here not be had, it goes to theirs by
            // itself. Never straight out.
            wanted.proxy = Some(address.clone());
            let via = idm_net::upstream::Upstream::parse(address, config.http.proxy_auth.clone());
            (via.is_some(), via)
        }
    };
    if ours {
        match crate::relay::Relay::start(limiter.clone(), via).await {
            Ok(relay) => {
                // yt-dlp hands it on to ffmpeg, which knows only the one kind.
                wanted.proxy = Some(match wanted.part {
                    Some(_) => relay.http_address(),
                    None => relay.address(),
                });
                return Some(relay);
            }
            Err(error) => tracing::warn!(%error, "yt-dlp will connect by itself"),
        }
    }
    wanted.limit_bps = limiter.as_ref().map_or(0, |limiter| limiter.tightest());
    None
}

/// Records the file a video really became.
///
/// In the stored row as well as the live one, or History keeps the name that
/// was guessed at the start and cannot open what it lists.
async fn went_to(inner: &Inner, id: JobId, path: &std::path::Path, bytes: u64) {
    let (Some(name), Some(dir)) = (path.file_name().and_then(|name| name.to_str()), path.parent())
    else {
        return;
    };
    let dir = dir.display().to_string();
    if let Some((store, row)) = row_of(inner, id).await
        && let Err(error) = store.set_job_destination(row, name, &dir)
    {
        tracing::warn!(%error, "could not record where a video went");
    }
    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.status.filename = name.to_owned();
        record.status.output_dir = dir;
        record.status.downloaded = bytes;
        record.status.total = Some(bytes);
    }
}

/// Records a finished file that this download, and nothing else, put there.
async fn it_made(inner: &Inner, id: JobId, path: &Path, bytes: u64) {
    let renamed = {
        let mut jobs = inner.jobs.lock().await;
        let Some(record) = jobs.get_mut(&id) else { return };
        record.made = Some(path.to_path_buf());
        path.file_name().and_then(|name| name.to_str()) != Some(&record.status.filename)
    };
    // By `Place::beside`, or because a stream becomes an .mp4.
    if renamed {
        went_to(inner, id, path, bytes).await;
    }
}

async fn run_stream(
    inner: &Arc<Inner>,
    id: JobId,
    config: &DownloadConfig,
) -> std::result::Result<Option<u64>, Failure> {
    let mut options = idm_net::stream::StreamOptions::new(config.output_dir.clone());
    options.filename = config.filename.clone();
    options.referrer = config.referrer.clone();
    options.cookies = config.cookies.clone();
    options.http = config.http.clone();
    options.limiter = config.fetch.limiter.clone();
    // Where `Request::FetchSidecar` installs ffmpeg. Without this the fetch
    // would succeed and change nothing: the copy would sit in the state
    // folder while every mux went on reporting ffmpeg missing.
    options.sidecar_dir = Some(crate::sidecars::dir());

    let progress_inner = Arc::clone(inner);
    let report = idm_net::stream::download(&config.url, &options, move |progress| {
        if let Ok(mut jobs) = progress_inner.jobs.try_lock()
            && let Some(record) = jobs.get_mut(&id)
        {
            record.moved_to(progress.bytes);
            // How many segments are still being fetched, capped by how many
            // are fetched at once. The status has no field for segments, and
            // inventing a total from the bytes so far would put a progress
            // bar on a number nobody measured.
            let outstanding = progress.segments_total.saturating_sub(progress.segments_done);
            record.status.connections = outstanding.min(STREAM_CONCURRENCY) as u32;
        }
    })
    .await
    .map_err(|error| Failure::from_cause(&error, error.cause()))?;

    if let Some(note) = report.note
        && let Some(record) = inner.jobs.lock().await.get_mut(&id)
    {
        record.status.note = Some(note);
    }
    it_made(inner, id, &report.path, report.bytes).await;
    Ok(Some(report.bytes))
}

/// Starts waiting downloads while there is room for them.
///
/// Called when a job is queued and again when one finishes, rather than on a
/// timer. A slot opening is an event this code already knows about, so
/// polling for it would only add latency to every handover.
///
/// The limit is about the origin and the link, not the disk. Each running
/// download opens its own fan of connections, so ten at once is not ten times
/// faster -- it is the same bandwidth split ten ways, with ten times the
/// chance of tripping a rate limit. How many connections one download
/// deserves is already measured; this decides how many downloads get to make
/// that decision at the same time.
fn pump(inner: Arc<Inner>) -> BoxFuture {
    Box::pin(async move {
        pump_inner(inner).await;
    })
}

/// A future whose `Send` is stated rather than inferred.
///
/// `pump` starts downloads and each download calls `pump` again as it
/// finishes. That mutual recursion leaves the compiler unable to settle
/// either future's auto traits -- each depends on the other -- and would
/// give the task's future its own type as a field. One boxed trait object
/// in the cycle resolves both.
type BoxFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

async fn pump_inner(inner: Arc<Inner>) {
    let limit = inner.settings.lock().await.max_concurrent_downloads.max(1);

    // Nothing starts inside a stop window. Read once here rather than per
    // pass: the window cannot end while this loop is running, and the task
    // that ends it calls `pump` again.
    if *inner.in_force.lock().await == crate::schedule::Action::Stop {
        return;
    }

    loop {
        // Read before the job registry is locked, never under it. The
        // queue table is small and changes rarely; reaching the disk for it
        // while holding the registry would put SQLite on the path of every
        // handover between downloads.
        let queues = inner.queues.lock().await.clone();

        let next = {
            let mut jobs = inner.jobs.lock().await;
            // Counted by whether the job has been handed out, not by
            // whether its task has got as far as marking itself running.
            // `start` only spawns; the state changes a moment later, so a
            // burst of enqueues would each see nothing running and start
            // everything at once.
            let outstanding = jobs.values().filter(|job| job.holds_a_slot()).count() as u32;
            if outstanding >= limit {
                return;
            }

            // The same count again, per queue, so each queue's own limit can
            // be applied to it. Counted the same way and in the same pass
            // for the same reason.
            let mut busy: HashMap<i64, u32> = HashMap::new();
            for job in jobs.values() {
                if let (true, Some(queue)) = (job.holds_a_slot(), job.queue) {
                    *busy.entry(queue).or_default() += 1;
                }
            }

            let waiting = in_turn(&jobs);

            // The first that *may* start, which is not always the first
            // waiting: see `queues::next_to_start`.
            match crate::queues::next_to_start(&waiting, &queues, &busy) {
                // Taken under the same lock that chose it, so two pumps
                // running at once cannot both start the same job.
                Some(id) => jobs.get_mut(&id).map(|job| {
                    job.waiting = false;
                    (id, job.config.clone())
                }),
                None => None,
            }
        };

        let Some((id, config)) = next else {
            return;
        };
        start(&inner, id, *config).await;
    }
}

/// Who is waiting for a slot, in the order they should be offered one.
///
/// The order they stand in, which is the order they were asked for in until
/// somebody drags one, except that a download which keeps failing goes behind
/// those that have failed less. By place alone, two dead links at the top of
/// the list hand the only slot back and forth and nothing below them is ever
/// tried.
///
/// One that has something to show for itself is forgiven the first failure:
/// that is a dropped connection, and a download most of the way through
/// should not lose its place to one.
fn in_turn(jobs: &HashMap<JobId, JobRecord>) -> Vec<(JobId, Option<i64>)> {
    let mut waiting: Vec<_> = jobs
        .iter()
        .filter(|(_, job)| job.waiting && job.status.state == JobState::Queued)
        .map(|(id, job)| {
            let failures = job.attempts.saturating_sub(u32::from(job.status.downloaded > 0));
            ((failures, job.status.position, id.0), *id, job.queue)
        })
        .collect();
    waiting.sort_by_key(|(turn, ..)| *turn);
    waiting.into_iter().map(|(_, id, queue)| (id, queue)).collect()
}

/// Spawns the download task for a job that has just been given a slot.
async fn start(inner: &Arc<Inner>, id: JobId, mut config: DownloadConfig) {
    config.refuse_pages = pages_are_videos(&config.url);
    // Held until the record knows how to stop the task, which cannot get past
    // its first line before then. Somebody pausing in between would otherwise
    // find nothing to stop, and leave a download running behind a row that
    // says Paused.
    let mut jobs = inner.jobs.lock().await;
    let Some(record) = jobs.get_mut(&id) else { return };
    // Stopped since it was chosen.
    if record.waiting || record.status.state != JobState::Queued {
        return;
    }
    // This attempt's own. What the last one left in it is over.
    config.place = Arc::new(idm_net::place::Place::beside());
    record.config.place = Arc::clone(&config.place);
    // One that failed with nothing to show gave its name back, and somebody
    // else may have it by now: two downloads writing one file, or a finished
    // one written over.
    let mut renamed = None;
    if record.claimed.is_none() && idm_torrent::Source::parse(&config.url).is_none() {
        let wanted = config.filename.clone().unwrap_or_else(|| record.status.filename.clone());
        let (name, path) = claim_destination(inner, &config.output_dir, &wanted).await;
        if name != wanted {
            record.status.filename.clone_from(&name);
            renamed = Some(name.clone());
        }
        config.filename = Some(name.clone());
        record.config.filename = Some(name);
        record.claimed = Some(path);
    }
    let login_typed = record.login_typed;
    let task = {
        let inner = Arc::clone(inner);
        tokio::spawn(async move {
            if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
                record.stage = Stage::of(&config.url);
                // From now, not from when it was asked for: it may have been
                // waiting its turn for an hour, and none of that was silence.
                record.last_progress = std::time::Instant::now();
            }
            set_state(&inner, id, JobState::Running).await;
            if let Some(name) = renamed
                && let Some((store, row)) = row_of(&inner, id).await
                && let Err(error) =
                    store.set_job_destination(row, &name, &config.output_dir.display().to_string())
            {
                tracing::warn!(%error, "could not record a download's new name");
            }
            stand_down(&inner).await;
            settle_the_way(&inner, &mut config, login_typed).await;

            // A manifest is not a file. Routed here rather than in the
            // caller so every client — the window, the browser extension,
            // the command line — gets streams without each one deciding.
            // Every scheme the engine accepts has to be routed here. Letting
            // a client hand over an ftp:// address and then sending it down
            // the HTTP path accepts the download and fails it with a message
            // about a "builder error" — which is exactly what happened when
            // the schemes were allowed in and this was not updated.
            let outcome = if let Some(source) = idm_torrent::Source::parse(&config.url) {
                run_torrent(&inner, id, &config, source).await
            } else if crate::video::part_of(&config.url).1.is_some() {
                // Nothing else here can take a piece out of the middle of one.
                set_stage(&inner, id, Stage::Supervised).await;
                run_video(&inner, id, &config).await.map_err(|refusal| {
                    refusal.unwrap_or_else(|| {
                        Failure::from_tool(
                            "Taking part of a video needs yt-dlp: get it in Settings, Video tools.",
                        )
                    })
                })
            } else if idm_net::stream::looks_like_manifest(&config.url) {
                run_stream(&inner, id, &config).await
            } else if idm_net::ftp::handles(&config.url) {
                run_ftp(&inner, id, &config).await
            } else if idm_net::sftp::handles(&config.url) {
                run_sftp(&inner, id, &config).await
            } else if let Some(total) = is_here_already(&inner, id).await {
                Ok(Some(total))
            } else {
                run_file(&inner, id, &config).await
            };

            // A page is not a file, and the refusal above says so exactly:
            // no length, nothing to fetch in parallel. What the person
            // wanted is the video the page is about, and working out which
            // of a site's streams that is -- for a thousand sites that each
            // change quarterly -- is yt-dlp's whole job.
            //
            // Only after the ordinary path has tried and only on that one
            // failure, so a plain download never pays for this; and only
            // when yt-dlp has already been fetched, deliberately, in
            // Settings. When it is absent the original refusal stands,
            // because "unable to determine file size" is the true answer
            // and installing a program uninvited is not an answer at all.
            let outcome = match outcome {
                Err(failure)
                    if worth_asking_yt_dlp(failure.kind, &config.url) && !has_begun(&config) =>
                {
                    set_stage(&inner, id, Stage::Supervised).await;
                    match run_video(&inner, id, &config).await {
                        Ok(total) => Ok(total),
                        // Nothing on it that it knows. A page then, and to
                        // be kept as one if the server lets it.
                        Err(Some(theirs)) if theirs.detail.contains("Unsupported URL") => {
                            if config.refuse_pages {
                                config.refuse_pages = false;
                                set_stage(&inner, id, Stage::of(&config.url)).await;
                                run_file(&inner, id, &config).await.map_err(|_| failure)
                            } else {
                                Err(failure)
                            }
                        }
                        // Nobody was after a video. What yt-dlp makes of a
                        // page that was sent in place of `setup.exe` is no
                        // use to whoever wanted that.
                        Err(Some(_)) if names_a_program(&config.url) => Err(failure),
                        // Its refusal when it had a go, ours when it was
                        // never there to have one.
                        Err(Some(theirs)) => Err(theirs),
                        Err(None) => Err(failure.for_want_of_yt_dlp()),
                    }
                }
                other => other,
            };

            match outcome {
                Ok(total) => {
                    // Everything that happens to a file after the bytes are
                    // all there. A step may refuse to deliver the download;
                    // a step that merely could not run does not.
                    set_stage(&inner, id, Stage::Finishing).await;
                    match after_the_bytes(&inner, id).await {
                        None => finish(&inner, id, JobState::Completed, total, None).await,
                        Some(refusal) => {
                            // Failed with the file left exactly where it is.
                            // Nothing here deletes anything.
                            finish(&inner, id, JobState::Failed, total, Some(refusal)).await;
                        }
                    }
                }
                Err(failure) => {
                    // The partial file and journal are deliberately left in
                    // place, so a retry resumes rather than restarts.
                    if failure.transient && !has_waited_enough(&inner, id, &failure).await {
                        schedule_retry(&inner, id, failure).await;
                    } else {
                        if is_shut_out(Some(failure.kind.code()))
                            && let Some(record) = inner.jobs.lock().await.get_mut(&id)
                            && record.signed_out
                        {
                            record.status.note = Some(BY_BROWSER.to_owned());
                        }
                        finish(&inner, id, JobState::Failed, None, Some(failure)).await;
                    }
                }
            }
            let_go(&inner, id).await;

            // A slot has just opened, so whatever is next can begin.
            pump(Arc::clone(&inner)).await;

            // Every finishing job asks whether the queue has now drained.
            // Doing it here rather than on a timer means the action fires as
            // soon as the last download lands.
            if let Some((armed, all_succeeded)) = maybe_arm(&inner).await {
                tokio::spawn(run_post_action(armed, all_succeeded, inner.store.clone()));
            }
        })
    };

    record.abort = Some(task.abort_handle());
}

/// Whether an address ends in something Windows runs or unpacks, which no
/// page about a video does.
fn names_a_program(url: &str) -> bool {
    const THESE: [&str; 9] = ["exe", "msi", "msix", "zip", "rar", "7z", "iso", "apk", "dmg"];
    names_a_file(url)
        && name_from_url(url)
            .rsplit_once('.')
            .is_some_and(|(_, ending)| THESE.iter().any(|it| ending.eq_ignore_ascii_case(it)))
}

/// The folder downloads go in, or why nothing can be put there now.
///
/// Not silently the default: a drive that has been unplugged since the folder
/// was chosen should be said out loud, because files appearing somewhere other
/// than where the person was told would be worse than a refusal. From the
/// browser it falls back to the browser's own downloader, which is the safe
/// direction.
fn folder_to_use(inner: &Inner, settings: &Settings) -> std::result::Result<PathBuf, String> {
    if settings.download_dir.is_empty() {
        return Ok(inner.output_dir.clone());
    }
    let chosen = PathBuf::from(&settings.download_dir);
    match std::fs::create_dir_all(&chosen) {
        Ok(()) => Ok(chosen),
        Err(error) => {
            Err(format!("the download folder {} is not available: {error}", chosen.display()))
        }
    }
}

/// As [`Engine::attach_credential`], for what has no engine to hand.
fn attach_credential(
    inner: &Inner,
    config: &mut idm_net::download::DownloadConfig,
    typed: Option<(String, String)>,
) {
    // The proxy's password first, because it is a different secret from
    // the site's and is wanted even when the site asks for nothing: the
    // proxy stands between this machine and every download, so a 407
    // stops a transfer that the origin would have served anonymously.
    if let idm_net::client::ProxyMode::Manual(address) = &config.http.proxy
        && let Some(found) = crate::credentials::for_proxy(inner.vault.as_ref(), address)
    {
        config.http.proxy_auth =
            Some(idm_net::auth::HttpCredential::new(found.username, found.secret.expose()));
    }

    let credential = match typed {
        Some((username, password)) => idm_net::auth::HttpCredential::new(username, password),
        None => {
            let Some(found) = crate::credentials::for_url(inner.vault.as_ref(), &config.url) else {
                return;
            };
            idm_net::auth::HttpCredential::new(found.username, found.secret.expose())
        }
    };
    config.log_in(credential);
}

/// Works out the proxy and the passwords afresh, for one attempt.
///
/// They were settled when the download was asked for. Somebody who then found
/// the proxy wrong, or was told a password was wanted and saved one, pressed
/// Try again and got the same answer until the app was restarted.
async fn settle_the_way(inner: &Inner, config: &mut DownloadConfig, login_typed: bool) {
    let settings = inner.settings.lock().await.clone();
    config.http.proxy = crate::proxy::mode_for(&settings, &config.url).await;
    config.http.proxy_auth = None;
    let typed = login_typed.then(|| (config.http.auth.take(), config.fetch.auth.take()));
    config.http.auth = None;
    config.fetch.auth = None;
    attach_credential(inner, config, None);
    if let Some((http, fetch)) = typed {
        config.http.auth = http;
        config.fetch.auth = fetch;
    }
}

/// The size of a download whose file is whole, where only what comes after
/// the last byte is left to do.
///
/// Closing the app while a large file was being scanned left it finished on
/// disk with nobody knowing, and all of it was fetched a second time.
async fn is_here_already(inner: &Inner, id: JobId) -> Option<u64> {
    let mut jobs = inner.jobs.lock().await;
    let record = jobs.get_mut(&id)?;
    let total = record.status.total.filter(|total| *total > 0)?;
    // The name was free when it was claimed, and no working file is left to
    // say that it is still being made.
    let path = record.claimed.clone().filter(|path| !has_part_file(path))?;
    let there = std::fs::metadata(&path).is_ok_and(|it| it.is_file() && it.len() == total);
    if record.status.downloaded == 0 || !there {
        return None;
    }
    record.made = Some(path);
    Some(total)
}

/// Calls off a shutdown that is counting down, now that there is more to do.
async fn stand_down(inner: &Inner) {
    if let Some(armed) = inner.armed.lock().await.take() {
        armed.canceller.cancel();
    }
}

async fn set_stage(inner: &Inner, id: JobId, stage: Stage) {
    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.stage = stage;
    }
}

async fn set_state(inner: &Inner, id: JobId, state: JobState) {
    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.status.state = state;
    }
    write_state(inner, id, state, None).await;
}

/// The row id for a live job, if the store is keeping one.
async fn row_of(inner: &Inner, id: JobId) -> Option<(Arc<idm_store::Store>, i64)> {
    let store = inner.store.clone()?;
    let row = *inner.rows.lock().await.get(&id)?;
    Some((store, row))
}

async fn write_state(
    inner: &Inner,
    id: JobId,
    state: JobState,
    outcome: Option<idm_store::Outcome<'_>>,
) {
    let Some((store, row)) = row_of(inner, id).await else {
        return;
    };
    let stored = match state {
        JobState::Queued => idm_store::JobState::Queued,
        JobState::Running => idm_store::JobState::Running,
        // Only ever what somebody asked for, so that it holds across a
        // restart. A download waiting for the network is still going, as far
        // as anyone reading this later is concerned.
        JobState::Paused => idm_store::JobState::Paused,
        JobState::Reconnecting => idm_store::JobState::Running,
        JobState::Completed => idm_store::JobState::Completed,
        JobState::Failed => idm_store::JobState::Failed,
        JobState::Cancelled => idm_store::JobState::Cancelled,
    };
    if let Err(error) = store.set_job_state(row, stored, outcome) {
        tracing::warn!(%error, "could not record the job state");
    }
}

/// The three parts of a failure, borrowed for the write.
fn outcome_of(failure: &Failure) -> idm_store::Outcome<'_> {
    idm_store::Outcome {
        kind: failure.kind.code(),
        summary: &failure.summary,
        detail: &failure.detail,
    }
}

/// Drops the mapping once a job is over, so the table does not grow for the
/// life of the process. The row itself stays; it is the history.
async fn forget_row(inner: &Inner, id: JobId) {
    inner.rows.lock().await.remove(&id);
}

/// Runs the after-the-bytes steps over a job's finished file.
///
/// Reads the path from the record rather than from the config, because the
/// filename may have been settled after the job was queued -- a server's
/// own name, or a `(2)` added to avoid overwriting something.
async fn after_the_bytes(inner: &Arc<Inner>, id: JobId) -> Option<Failure> {
    let settings = inner.settings.lock().await.clone();
    let path = {
        let jobs = inner.jobs.lock().await;
        let record = jobs.get(&id)?;
        PathBuf::from(&record.status.output_dir).join(&record.status.filename)
    };

    let (report, refusal) = crate::finish::run(&settings, &inner.output_dir, &path).await;
    if let Some(verdict) = &report.scan {
        tracing::debug!(?verdict, path = %path.display(), "scanned a finished download");
    }
    if let Some(unpacked) = &report.unpacked {
        tracing::debug!(?unpacked, path = %path.display(), "unpacked a finished archive");
        if let Some(note) = unpacked.note()
            && let Some(record) = inner.jobs.lock().await.get_mut(&id)
        {
            record.status.note = Some(note);
        }
    }
    if let Some(ran) = &report.hook {
        tracing::debug!(?ran, path = %path.display(), "ran the post-download hook");
    }
    refusal
}

async fn finish(
    inner: &Inner,
    id: JobId,
    state: JobState,
    total: Option<u64>,
    failure: Option<Failure>,
) {
    if let Some(record) = inner.jobs.lock().await.get_mut(&id) {
        record.status.state = state;
        // The short line, not the whole explanation: the window has one row
        // of space for this, and the full text is kept in the store for
        // History's Technical details to open.
        record.status.error = failure.as_ref().map(|failure| failure.summary.clone());
        record.status.error_kind = failure.as_ref().map(|failure| failure.kind.code().to_owned());
        if let Some(total) = total {
            record.status.total = Some(total);
            record.status.downloaded = total;
        }
        record.abort = None;
    }

    // The state first. Once the row is finished the progress writer leaves it
    // alone, so whatever it had in hand cannot land on top of the final size.
    write_state(inner, id, state, failure.as_ref().map(outcome_of)).await;
    if let Some((store, row)) = row_of(inner, id).await
        && let Some(total) = total
        && let Err(error) = store.update_progress(row, total, Some(total))
    {
        tracing::warn!(%error, "could not record the final size");
    }
}

impl Engine {
    /// Records a pairing request. Never approves it.
    async fn request_pairing(&self, client: &ClientInfo, label: String, by_hand: bool) -> Response {
        let Some(client_id) = client.client_id.clone() else {
            return Response::Rejected {
                reason: "this client did not identify itself, so it cannot be paired".into(),
            };
        };
        match self.inner.pairings.lock().await.request(&client_id, &label, by_hand) {
            PairingOutcome::AlreadyPaired => Response::PairingApproved,
            // Said as a refusal on purpose. The extension's greeting is also
            // its status check, and "approved" here would have it report
            // connected while every download it handed over was declined.
            PairingOutcome::SwitchedOff => {
                Response::Rejected { reason: "this browser is switched off in DivinePulse".into() }
            }
            PairingOutcome::TurnedDown => Response::Rejected {
                reason: "this browser was turned down in DivinePulse; ask again from the \
                         extension's own button"
                    .into(),
            },
            PairingOutcome::Pending { request_id, fresh } => {
                // Deliberately only a notice: approval has to come from the
                // app, which is a different client on a different connection.
                // Only for a new request -- an extension re-greets on every
                // service worker wake, and repeating the same approval line
                // reads like several browsers are asking.
                if fresh {
                    eprintln!(
                        "Pairing requested by {label:?}. Approve with:  idm --approve {request_id}"
                    );
                }
                Response::PairingPending { request_id }
            }
        }
    }

    /// How things stand with one client, without asking anybody anything.
    async fn pairing_state(&self, client: &ClientInfo) -> Response {
        let integration = self.inner.settings.lock().await.browser_integration;
        let id = client.client_id.as_deref().unwrap_or_default();
        let mut pairings = self.inner.pairings.lock().await;
        let paired = pairings.is_paired(id);
        Response::PairingState {
            enabled: integration && (!paired || pairings.is_enabled(id)),
            paired,
            waiting: pairings.is_waiting(id),
        }
    }

    /// Attaches the saved password for this download's host, if there is one.
    ///
    /// The same `Arc` goes to both halves of the config, and that is the
    /// point rather than an economy: `http` is used by the probe and the
    /// mirror check, `fetch` by every lane, and a Digest nonce count has to
    /// be one counter across all of them. Two would hand out repeats and a
    /// correct server would start refusing them under load.
    ///
    /// Nothing is read before this, so a download from a host with no saved
    /// password carries no credential at all rather than an empty one.
    /// Gives a download whatever login it should use.
    ///
    /// `typed` is a name and password supplied for this one download, which
    /// wins over anything saved for the same site: typing a password now is
    /// a clearer instruction than having saved one some time ago, and the
    /// commonest reason to type one is that the saved one is wrong.
    async fn attach_credential(
        &self,
        config: &mut idm_net::download::DownloadConfig,
        typed: Option<(String, String)>,
    ) {
        attach_credential(&self.inner, config, typed);
    }

    async fn list_pairings(&self) -> Response {
        let mut store = self.inner.pairings.lock().await;
        Response::Pairings { paired: store.paired(), pending: store.pending() }
    }

    async fn approve_pairing(&self, request_id: String) -> Response {
        match self.inner.pairings.lock().await.approve(&request_id) {
            Some(paired) => {
                eprintln!("Paired {:?}.", paired.label);
                Response::PairingApproved
            }
            None => Response::Rejected { reason: "no such pairing request".into() },
        }
    }

    async fn deny_pairing(&self, request_id: String) -> Response {
        if self.inner.pairings.lock().await.deny(&request_id) {
            Response::Pong
        } else {
            Response::Rejected { reason: "no such pairing request".into() }
        }
    }

    async fn revoke_pairing(&self, client_id: String) -> Response {
        if self.inner.pairings.lock().await.revoke(&client_id) {
            Response::Pong
        } else {
            Response::Rejected { reason: "that client was not paired".into() }
        }
    }

    async fn set_browser_enabled(&self, client_id: String, enabled: bool) -> Response {
        if self.inner.pairings.lock().await.set_enabled(&client_id, enabled) {
            Response::Pong
        } else {
            Response::Rejected { reason: "that client was not paired".into() }
        }
    }

    /// The queues, with what each is running and holding right now.
    async fn list_queues(&self) -> Response {
        let queues = self.inner.queues.lock().await.clone();
        let jobs = self.inner.jobs.lock().await;

        let mut running: HashMap<i64, u32> = HashMap::new();
        let mut waiting: HashMap<i64, u32> = HashMap::new();
        for job in jobs.values() {
            let Some(queue) = job.queue else { continue };
            // Counted the way `pump` counts, so the window's numbers and the
            // scheduler's cannot disagree: a job that has been handed a slot
            // is running even in the moment before its task says so.
            match (job.waiting, job.status.state) {
                (false, JobState::Queued | JobState::Running) => {
                    *running.entry(queue).or_default() += 1;
                }
                (true, JobState::Queued) => *waiting.entry(queue).or_default() += 1,
                _ => {}
            }
        }
        drop(jobs);

        // From the limiters rather than from the store: they are kept in
        // step with it by `reload_queues`, and reading them costs an atomic
        // load where the store would cost a query on every snapshot tick.
        let limits = self.inner.queue_limiters.lock().await;

        Response::Queues {
            queues: queues
                .into_iter()
                .map(|queue| QueueView {
                    speed_limit: limits.get(&queue.id).map_or(0, |limiter| limiter.rate()),
                    running: running.get(&queue.id).copied().unwrap_or(0),
                    waiting: waiting.get(&queue.id).copied().unwrap_or(0),
                    id: queue.id,
                    name: queue.name,
                    max_concurrent: queue.max_concurrent,
                    enabled: queue.enabled,
                })
                .collect(),
        }
    }

    /// Creates a queue, or changes the concurrency of the one with that name.
    async fn set_queue(&self, name: String, max_concurrent: u32) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_STORE.into() };
        };
        let name = match crate::queues::vet_name(&name) {
            Ok(name) => name,
            Err(reason) => return Response::Rejected { reason },
        };
        let max_concurrent = match crate::queues::vet_limit(max_concurrent) {
            Ok(limit) => limit,
            Err(reason) => return Response::Rejected { reason },
        };

        match store.upsert_queue(&name, max_concurrent) {
            Ok(_) => {
                self.reload_queues().await;
                // Raising a limit means there may be room now that there was
                // not a moment ago, and nothing else would notice: a slot
                // opening is normally a download finishing.
                pump(Arc::clone(&self.inner)).await;
                self.list_queues().await
            }
            Err(error) => Response::Rejected { reason: error.to_string() },
        }
    }

    async fn enable_queue(&self, id: i64, enabled: bool) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_STORE.into() };
        };
        if let Err(error) = store.set_queue_enabled(id, enabled) {
            return Response::Rejected { reason: error.to_string() };
        }
        self.reload_queues().await;
        // Switching a queue off stops it starting anything more; it
        // deliberately does not stop what is already running. Stopping a
        // download mid-flight is what Pause is for, and doing it here would
        // make one click on a queue interrupt several transfers that were
        // going perfectly well.
        if enabled {
            pump(Arc::clone(&self.inner)).await;
        }
        self.list_queues().await
    }

    /// Removes a queue, keeping its downloads.
    async fn remove_queue(&self, id: i64) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_STORE.into() };
        };
        match store.remove_queue(id) {
            Ok(false) => return Response::Rejected { reason: "there is no such queue".into() },
            Err(error) => return Response::Rejected { reason: error.to_string() },
            Ok(true) => {}
        }

        // The row's own `queue_id` is cleared by the foreign key; the live
        // jobs are not, and one left pointing at a queue that has gone would
        // be read as unqueued by the scheduler anyway. Cleared here so that
        // the window stops showing a name that no longer exists.
        {
            let mut jobs = self.inner.jobs.lock().await;
            for job in jobs.values_mut() {
                if job.queue == Some(id) {
                    if let Some(own) = &job.config.fetch.limiter {
                        own.move_within(Arc::clone(&self.inner.limiter));
                    }
                    job.queue = None;
                    job.status.queue = None;
                }
            }
        }
        self.reload_queues().await;
        pump(Arc::clone(&self.inner)).await;
        self.list_queues().await
    }

    /// Moves a download into a queue, or out of one.
    /// Caps one download's rate, now rather than when it next starts.
    async fn set_job_limit(&self, id: JobId, bytes_per_sec: u64) -> Response {
        let limiter = {
            let mut jobs = self.inner.jobs.lock().await;
            let Some(record) = jobs.get_mut(&id) else {
                return Response::Rejected { reason: "there is no such download".into() };
            };
            record.status.speed_limit = bytes_per_sec;
            record.config.fetch.limiter.clone()
        };

        // The running task holds a clone of this very `Arc`, so retuning it
        // here is what makes the change take hold mid-download rather than
        // at the next start.
        if let Some(limiter) = limiter {
            limiter.set_rate(bytes_per_sec);
        }

        if let (Some(store), Some(row)) =
            (self.inner.store.clone(), self.inner.rows.lock().await.get(&id).copied())
            && let Err(error) = store.set_job_limit(row, bytes_per_sec as i64)
        {
            tracing::warn!(%error, "could not record the download's speed limit");
        }
        self.status(Some(id)).await
    }

    /// Stops a torrent seeding, before whatever target it was working to.
    async fn stop_seeding(&self, id: JobId) -> Response {
        let Some(watching) = self.inner.seeders.lock().await.remove(&id) else {
            return Response::Rejected { reason: "that download is not seeding".into() };
        };
        // Aborted rather than signalled: the task is a poll loop with
        // nothing to say to it, and its `TorrentUse` guard is released by
        // the drop, which is what lets the session be put away.
        watching.abort();

        if let Some(torrent) = self.inner.live_torrents.lock().await.get(&id).cloned() {
            torrent.stop_seeding().await;
        }
        settle_seeding(&self.inner, id).await;
        self.status(Some(id)).await
    }

    /// Answers a torrent that is waiting to be told which files to fetch.
    async fn choose_torrent_files(&self, id: JobId, files: Vec<usize>) -> Response {
        // Tidied here as well as in idm-torrent: what is stored and shown
        // should be the same list librqbit is handed, not a near miss of it.
        let mut chosen: Vec<usize> = files;
        chosen.sort_unstable();
        chosen.dedup();
        if chosen.is_empty() {
            return Response::Rejected {
                reason: "choose at least one file, or cancel the download".into(),
            };
        }

        // Taken, not peeked at: the sender is good for one answer, and
        // leaving it in place would let a second request find a channel
        // nobody is listening to any more.
        let tell = self.inner.pickers.lock().await.remove(&id);
        if tell.is_none() {
            // Nobody is waiting, so this is a change of mind about a torrent
            // already going. Put to the torrent engine first: it can refuse,
            // and a choice recorded but not in force would come true at the
            // next restart, long after anybody remembered making it.
            let finished = self
                .inner
                .jobs
                .lock()
                .await
                .get(&id)
                .is_some_and(|job| job.status.state == JobState::Completed);
            let torrent = self.inner.live_torrents.lock().await.get(&id).cloned();
            let Some(torrent) = torrent.filter(|_| !finished) else {
                return Response::Rejected {
                    reason: "that download is not waiting for a choice of files".into(),
                };
            };
            if let Err(error) = torrent.choose(&chosen).await {
                return Response::Rejected { reason: error.to_string() };
            }
        }

        // Recorded before a waiting torrent is told, so a crash between the
        // two leaves the choice made rather than the download started blind.
        if let Some(record) = self.inner.jobs.lock().await.get_mut(&id) {
            record.torrent_files = Some(chosen.clone());
            if let Some(view) = record.status.torrent.as_mut() {
                for file in &mut view.files {
                    file.chosen = chosen.contains(&file.index);
                }
            }
        }
        if let (Some(store), Some(row)) =
            (self.inner.store.clone(), self.inner.rows.lock().await.get(&id).copied())
            && let Ok(written) = serde_json::to_string(&chosen)
            && let Err(error) = store.set_torrent_files(row, Some(&written))
        {
            tracing::warn!(%error, "could not record the chosen files");
        }

        // The receiver is gone only if the job stopped waiting -- cancelled,
        // or timed out between the lookup above and here.
        if let Some(tell) = tell
            && tell.send(chosen).is_err()
        {
            return Response::Rejected { reason: "that download is no longer waiting".into() };
        }
        self.status(Some(id)).await
    }

    /// A torrent's files, peers and trackers, for somebody looking at them.
    async fn torrent_details(&self, id: JobId) -> Response {
        let Some(files) = self
            .inner
            .jobs
            .lock()
            .await
            .get(&id)
            .and_then(|job| job.status.torrent.as_ref())
            .map(|view| view.files.clone())
        else {
            return Response::Rejected { reason: "there is nothing more to say about it".into() };
        };
        let torrent = self.inner.live_torrents.lock().await.get(&id).cloned();
        let in_order = self.inner.readers.lock().await.get(&id).map(|reader| reader.file);

        Response::TorrentDetails {
            details: idm_ipc::TorrentDetails {
                folder: torrent
                    .as_ref()
                    .map(|torrent| torrent.output_folder().display().to_string()),
                // Nothing measured yet, or nothing there: only the first of
                // those is worth telling apart, and only while it runs.
                files_measured: torrent
                    .as_ref()
                    .is_none_or(|torrent| !torrent.progress().file_progress.is_empty()),
                files,
                in_order,
                peers: torrent
                    .as_ref()
                    .map(|torrent| torrent.peers())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|peer| idm_ipc::TorrentPeer {
                        address: peer.address,
                        client: peer.client,
                        transport: peer.transport,
                        fetched: peer.fetched,
                        uploaded: peer.uploaded,
                        incoming: peer.incoming,
                    })
                    .collect(),
                trackers: torrent.map(|torrent| torrent.trackers()).unwrap_or_default(),
            },
        }
    }

    /// Fetches one file of a torrent from the front, or stops doing so.
    async fn fetch_in_order(&self, id: JobId, file: Option<usize>) -> Response {
        let Some(file) = file else {
            self.inner.readers.lock().await.remove(&id);
            return self.torrent_details(id).await;
        };
        let wanted = self
            .inner
            .jobs
            .lock()
            .await
            .get(&id)
            .filter(|job| job.status.state == JobState::Running)
            .and_then(|job| job.status.torrent.as_ref())
            .and_then(|view| view.files.iter().find(|listed| listed.index == file))
            .is_some_and(|listed| listed.chosen && !listed.padding);
        let torrent = self.inner.live_torrents.lock().await.get(&id).cloned();
        let Some(torrent) = torrent.filter(|_| wanted) else {
            return Response::Rejected {
                reason: "only a file being fetched right now can be put in order".into(),
            };
        };

        {
            let mut readers = self.inner.readers.lock().await;
            // One per torrent, so asking for another file moves on to it.
            readers.remove(&id);
            if readers.len() >= MAX_IN_ORDER {
                return Response::Rejected {
                    reason: format!(
                        "{MAX_IN_ORDER} torrents are already fetching a file in order; stop one \
                         of them first"
                    ),
                };
            }
            let inner = Arc::clone(&self.inner);
            let task = tokio::spawn(async move {
                if let Err(error) = torrent.fetch_in_order(file).await {
                    tracing::warn!(%error, "stopped fetching a file in order");
                }
                let mut readers = inner.readers.lock().await;
                if readers.get(&id).is_some_and(|reader| reader.file == file) {
                    readers.remove(&id);
                }
            });
            readers.insert(id, InOrder { file, task: task.abort_handle() });
        }
        self.torrent_details(id).await
    }

    async fn assign_queue(&self, id: JobId, queue: Option<i64>) -> Response {
        if let Some(wanted) = queue {
            let queues = self.inner.queues.lock().await;
            if crate::queues::find(&queues, wanted).is_none() {
                return Response::Rejected { reason: "that queue no longer exists".into() };
            }
        }

        let limit = queue_limiter(&self.inner, queue).await;
        let moved = {
            let mut jobs = self.inner.jobs.lock().await;
            match jobs.get_mut(&id) {
                Some(job) => {
                    // Its speed as well as its turn, now rather than at the
                    // next restart.
                    if let Some(own) = &job.config.fetch.limiter {
                        own.move_within(limit);
                    }
                    job.queue = queue;
                    job.status.queue = queue;
                    Some(job.status.position)
                }
                None => None,
            }
        };
        let Some(position) = moved else {
            return Response::Rejected { reason: "there is no such download".into() };
        };

        if let (Some(store), Some(row)) =
            (self.inner.store.clone(), self.inner.rows.lock().await.get(&id).copied())
            && let Err(error) = store.assign_to_queue(row, queue)
        {
            tracing::warn!(%error, "could not record the queue change");
        }
        // The store sends anything assigned to a queue to the back of it.
        // Here changing queue is not a change of place, so its own is put
        // back.
        write_positions(&self.inner, &[(id, position)]).await;

        // Taking a download out of a queue, or into one with room, may mean
        // it can start now.
        pump(Arc::clone(&self.inner)).await;
        self.list_queues().await
    }

    /// Re-reads the queues from the store into the copy the scheduler uses.
    async fn reload_queues(&self) {
        let Some(store) = &self.inner.store else { return };
        let rows = read_queues(store.as_ref());
        *self.inner.queues.lock().await = for_scheduling(&rows);

        // The limiters follow the list: one that has gone takes its limiter
        // with it, one that has just arrived gets one, and one that is still
        // here is retuned rather than replaced -- downloads running under it
        // hold that very `Arc`.
        let mut limiters = self.inner.queue_limiters.lock().await;
        limiters.retain(|id, _| rows.iter().any(|queue| queue.id == *id));
        for queue in &rows {
            match limiters.get(&queue.id) {
                Some(limiter) => limiter.set_rate(queue.speed_limit),
                None => {
                    let within = idm_net::limiter::RateLimiter::within(
                        queue.speed_limit,
                        Arc::clone(&self.inner.limiter),
                    );
                    limiters.insert(queue.id, Arc::new(within));
                }
            }
        }
    }

    /// Caps everything one queue runs. Zero lifts the cap.
    async fn set_queue_limit(&self, id: i64, bytes_per_sec: u64) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_STORE.into() };
        };
        if crate::queues::find(&self.inner.queues.lock().await, id).is_none() {
            return Response::Rejected { reason: "there is no such queue".into() };
        }
        if let Err(error) = store.set_queue_limit(id, bytes_per_sec as i64) {
            return Response::Rejected { reason: error.to_string() };
        }
        // Which retunes the live limiter, so downloads already running under
        // this queue feel it now rather than at their next start.
        self.reload_queues().await;
        self.list_queues().await
    }

    /// The most of an archive's index that will be fetched.
    ///
    /// A directory is about fifty bytes an entry, so this is tens of
    /// thousands of files -- past the point where a list is useful, and
    /// well short of a number a hostile archive could use to make this
    /// hold a lot of memory.
    const MOST_INDEX_BYTES: usize = 2 << 20;

    /// Lists what is inside an archive, reading only its index.
    ///
    /// Two reads at most: the tail, which holds the record saying where
    /// the index is, and then the index itself -- unless the tail already
    /// contained it, which it does for any archive of a few thousand
    /// files. A four-gigabyte archive costs the same as a small one.
    /// Collects the links on a page.
    ///
    /// The refusals here are the same shape as `peek_archive`'s and for a
    /// stronger version of the same reason: this one makes the engine
    /// fetch, in sequence, a series of addresses it worked out for itself.
    /// Writes everything still to download out as a text list.
    async fn export_list(&self) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Error { message: "there is no store to read".into() };
        };
        // The store rather than the live job map, because mirrors are kept
        // on the row: a download restored after a restart has them there
        // and nowhere else.
        let rows = match tokio::task::spawn_blocking(move || store.unfinished_jobs()).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => return Response::Error { message: error.to_string() },
            Err(error) => return Response::Error { message: error.to_string() },
        };

        let items: Vec<crate::list::Wanted> = rows
            .into_iter()
            .map(|row| crate::list::Wanted {
                url: row.url,
                mirrors: row.mirrors,
                // The name it is actually being saved as, not the one the
                // address suggests: somebody who renamed a download meant
                // it, and an export that dropped the rename would come
                // back as a different file.
                filename: Some(row.filename),
                referrer: row.referrer,
            })
            .collect();

        Response::Listed { text: crate::list::write(&items), items: items.len() }
    }

    /// Reads a list of downloads and queues what is in it.
    async fn import_list(
        &self,
        client: &ClientInfo,
        name: &str,
        text: &str,
        queue: Option<i64>,
    ) -> Response {
        let (wanted, mut skipped) = crate::list::read(name, text);
        if wanted.is_empty() {
            return Response::Rejected {
                reason: "there was nothing in that file that could be downloaded".into(),
            };
        }

        let mut added = 0;
        for item in wanted {
            let request = idm_ipc::DownloadRequest {
                url: item.url,
                mirrors: item.mirrors,
                filename: item.filename,
                referrer: item.referrer,
                queue,
                ..Default::default()
            };
            // Through `enqueue`, not around it: a list is a file from
            // somewhere else, and every rule a typed address goes through
            // applies to one that arrived in a text file.
            match self.enqueue(client, request).await {
                Response::Accepted { .. } => added += 1,
                _ => skipped += 1,
            }
        }

        Response::Imported { added, skipped }
    }

    async fn grab_links(&self, url: String, follow: idm_ipc::GrabDepth) -> Response {
        // The same vetting a download gets. Narrowed further inside the
        // grabber, which takes http and https only -- a magnet names a
        // swarm and has no links on it.
        let request = idm_ipc::DownloadRequest { url: url.clone(), ..Default::default() };
        if let Err(reason) = request.validate_with(true) {
            return Response::Rejected { reason };
        }

        let settings = self.inner.settings.lock().await.clone();
        let http = idm_net::client::HttpConfig {
            proxy: crate::proxy::mode_for(&settings, &url).await,
            ..Default::default()
        };

        if crate::video::is_a_list(&url) {
            return Self::list_videos(&url, &http.proxy).await;
        }

        let depth = match follow {
            idm_ipc::GrabDepth::ThisPage => crate::grab::Depth::ThisPage,
            idm_ipc::GrabDepth::AndWhatItLinksTo => crate::grab::Depth::AndWhatItLinksTo,
        };

        match crate::grab::grab(&http, &url, depth).await {
            Ok(grab) => Response::Grabbed {
                links: grab
                    .links
                    .into_iter()
                    .map(|link| idm_ipc::GrabbedLinkView {
                        category: crate::category::category_for(
                            link.url.rsplit('/').next().unwrap_or_default(),
                        )
                        .map(str::to_owned),
                        url: link.url,
                        text: link.text,
                        from: link.from,
                        name: None,
                    })
                    .collect(),
                pages: grab.pages.len(),
                note: grab.note,
                videos: false,
                feed: false,
            },
            // Not a page. A feed then, if it is written like one.
            Err(refusal @ crate::grab::GrabError::NotAPage(_)) => {
                match read_feed(&url, http.proxy).await {
                    Ok(feed) => Self::list_feed(&url, feed),
                    Err(_) => Response::Rejected { reason: refusal.to_string() },
                }
            }
            Err(error) => Response::Rejected { reason: error.to_string() },
        }
    }

    /// What yt-dlp says is in a list, or why it cannot say.
    async fn videos_of(
        url: &str,
        proxy: &idm_net::client::ProxyMode,
        most: usize,
    ) -> Result<Vec<crate::video::Listed>, String> {
        let tools = crate::sidecars::dir();
        let program = crate::video::find(&tools).map_err(|error| match error {
            crate::video::VideoError::Missing(_) => {
                "To see the videos in a list, get yt-dlp in Settings, Video tools".to_owned()
            }
            error => error.to_string(),
        })?;
        let proxy = match proxy {
            idm_net::client::ProxyMode::Manual(address) => Some(address.as_str()),
            _ => None,
        };
        let deno = crate::video::find_deno(&tools);
        crate::video::list_with(
            &program,
            &crate::follows::list_of(url),
            deno.as_deref(),
            proxy,
            most,
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// What there is in a feed to download, for the same picker again.
    fn list_feed(url: &str, feed: crate::feed::Feed) -> Response {
        if feed.items.is_empty() && feed.only_to_read > 0 {
            return Response::Rejected {
                reason: "there is nothing to download in that feed, only pages to read".into(),
            };
        }
        let more = feed.items.len().saturating_sub(crate::grab::MOST_LINKS);
        let note = match (more, feed.only_to_read) {
            (0, 0) => None,
            (0, 1) => Some("1 more has nothing to download".to_owned()),
            (0, pages) => Some(format!("{pages} more have nothing to download")),
            _ => Some(format!("only the first {} are shown", crate::grab::MOST_LINKS)),
        };
        Response::Grabbed {
            links: feed
                .items
                .into_iter()
                .take(crate::grab::MOST_LINKS)
                .map(|item| idm_ipc::GrabbedLinkView {
                    category: crate::category::category_for(
                        item.name.as_deref().unwrap_or(
                            item.url
                                .split(['?', '#'])
                                .next()
                                .unwrap_or_default()
                                .rsplit('/')
                                .next()
                                .unwrap_or_default(),
                        ),
                    )
                    .map(str::to_owned),
                    url: item.url,
                    text: item.title,
                    from: url.to_owned(),
                    name: item.name,
                })
                .collect(),
            pages: 1,
            note,
            videos: false,
            feed: true,
        }
    }

    /// The videos of a playlist, for the same picker as a page's links.
    async fn list_videos(url: &str, proxy: &idm_net::client::ProxyMode) -> Response {
        match Self::videos_of(url, proxy, crate::grab::MOST_LINKS).await {
            Ok(videos) => Response::Grabbed {
                note: (videos.len() >= crate::grab::MOST_LINKS)
                    .then(|| format!("only the first {} are shown", crate::grab::MOST_LINKS)),
                links: videos
                    .into_iter()
                    .map(|video| idm_ipc::GrabbedLinkView {
                        category: Some("Video".into()),
                        url: video.url,
                        text: video.title,
                        from: url.to_owned(),
                        name: video.name,
                    })
                    .collect(),
                pages: 1,
                videos: true,
                feed: false,
            },
            Err(reason) => Response::Rejected { reason },
        }
    }

    async fn follow(&self, url: String, words: String) -> Response {
        let request = idm_ipc::DownloadRequest { url: url.clone(), ..Default::default() };
        if let Err(reason) = request.validate_with(true) {
            return Response::Rejected { reason };
        }
        let feed = !crate::video::is_a_list(&url);
        if feed {
            // Read once now, so that one that is not a feed is said to be so
            // to whoever is standing here, and not in Settings an hour later.
            let settings = self.inner.settings.lock().await.clone();
            let proxy = crate::proxy::mode_for(&settings, &url).await;
            if let Err(reason) = read_feed(&url, proxy).await {
                return Response::Rejected { reason };
            }
        }
        let url = crate::follows::list_of(&url);
        {
            let mut follows = self.inner.follows.lock().await;
            if follows.iter().any(|follow| follow.url == url) {
                return Response::Rejected { reason: "that list is followed already".into() };
            }
            if follows.len() >= crate::follows::MOST_FOLLOWED {
                return Response::Rejected {
                    reason: format!("at most {} lists", crate::follows::MOST_FOLLOWED),
                };
            }
            let id = follows.iter().map(|follow| follow.id).max().unwrap_or(0) + 1;
            let mut follow = crate::follows::Follow::new(id, url);
            (follow.feed, follow.words) = (feed, words.trim().to_owned());
            follows.push(follow);
            crate::follows::save(
                &self.inner.settings_file.with_file_name("follows.json"),
                &follows,
            );
        }
        self.inner.follow_added.notify_one();
        self.list_follows().await
    }

    async fn unfollow(&self, id: u64) -> Response {
        {
            let mut follows = self.inner.follows.lock().await;
            follows.retain(|follow| follow.id != id);
            crate::follows::save(
                &self.inner.settings_file.with_file_name("follows.json"),
                &follows,
            );
        }
        self.list_follows().await
    }

    async fn list_follows(&self) -> Response {
        let now = unix_now();
        let follows = self.inner.follows.lock().await;
        Response::Follows {
            follows: follows
                .iter()
                .map(|follow| idm_ipc::FollowView {
                    id: follow.id,
                    url: follow.url.clone(),
                    title: follow.title.clone(),
                    looked: (follow.checked > 0).then(|| now.saturating_sub(follow.checked)),
                    error: follow.error.clone(),
                    started: follow.started,
                    feed: follow.feed,
                    words: follow.words.clone(),
                })
                .collect(),
        }
    }

    async fn data_allowance(&self) -> Response {
        let (limit, hours) = {
            let settings = self.inner.settings.lock().await;
            (settings.data_allowance_bytes, settings.data_allowance_hours)
        };
        let used = *self.inner.allowance.lock().await;
        let spent = self.inner.spent_until.lock().await.is_some();
        let ends = used.began + u64::from(hours.max(1)) * 3600;
        Response::DataAllowance {
            allowance: (limit > 0).then(|| idm_ipc::AllowanceView {
                limit,
                used: used.used,
                spent,
                renews_in: (used.began > 0).then(|| ends.saturating_sub(unix_now()).div_ceil(60)),
            }),
        }
    }

    async fn peek_archive(&self, url: String) -> Response {
        // A fetch of this program's choosing, to an address somebody else
        // would be naming. That is the shape of request a page, or the
        // network, should not be able to make this machine send.

        // The same vetting a download gets, because this is the same kind
        // of act: an address from a client, fetched by this process.
        let request = idm_ipc::DownloadRequest { url: url.clone(), ..Default::default() };
        if let Err(reason) = request.validate_with(true) {
            return Response::Rejected { reason };
        }

        let settings = self.inner.settings.lock().await.clone();
        let http = idm_net::client::HttpConfig {
            proxy: crate::proxy::mode_for(&settings, &url).await,
            ..Default::default()
        };

        let tail = match idm_net::range::read_suffix(
            &http,
            &url,
            crate::archive::TAIL_BYTES,
            crate::archive::TAIL_BYTES * 2,
        )
        .await
        {
            Ok(window) => window,
            // Hitting the cap on a *tail* read means the server sent the
            // file from the beginning instead of its end, which is the
            // same refusal as below said from a different angle. The byte
            // count is accurate and tells nobody anything.
            Err(idm_net::range::RangeError::TooLarge { .. }) => {
                return Response::Rejected { reason: WHOLE_FILE_ONLY.into() };
            }
            Err(error) => return Response::Rejected { reason: error.to_string() },
        };

        if !tail.is_ranged() {
            // The server sent the whole file from the start. For a small
            // archive that is still usable -- the index is in there -- but
            // for a large one these are the opening bytes and the index is
            // not among them.
            let Some(total) = tail.total else {
                return Response::Rejected {
                    reason: "that server will not send part of a file, so this would mean \
                             downloading all of it"
                        .into(),
                };
            };
            if total as usize > tail.bytes.len() {
                return Response::Rejected {
                    reason: "that server will not send part of a file, so this would mean \
                             downloading all of it"
                        .into(),
                };
            }
        }

        let tail_at = tail.offset.unwrap_or(0);
        let index = match crate::archive::find_index(&tail.bytes, tail_at) {
            Ok(index) => index,
            Err(error) => return Response::Rejected { reason: error.to_string() },
        };

        if index.size as usize > Self::MOST_INDEX_BYTES {
            return Response::Rejected {
                reason: "that archive lists too many files to preview".into(),
            };
        }

        // Already in hand when the index sits inside the tail, which it
        // does for anything short of a few thousand files. Saves a round
        // trip on the common case rather than always asking twice.
        let directory = match index.offset.checked_sub(tail_at) {
            Some(within)
                if (within as usize).saturating_add(index.size as usize) <= tail.bytes.len() =>
            {
                tail.bytes[within as usize..(within + index.size) as usize].to_vec()
            }
            _ => match idm_net::range::read_at(
                &http,
                &url,
                index.offset,
                index.size as usize,
                Self::MOST_INDEX_BYTES,
            )
            .await
            {
                Ok(window) if window.is_ranged() => window.bytes,
                Ok(_) => {
                    return Response::Rejected {
                        reason: "that server stopped honouring ranges partway".into(),
                    };
                }
                Err(error) => return Response::Rejected { reason: error.to_string() },
            },
        };

        match crate::archive::list(&directory, index.entries) {
            Ok(listing) => Response::Archive {
                total_uncompressed: listing.entries.iter().map(|entry| entry.uncompressed).sum(),
                entries: listing
                    .entries
                    .into_iter()
                    .map(|entry| idm_ipc::ArchiveEntryView {
                        name: entry.name,
                        compressed: entry.compressed,
                        uncompressed: entry.uncompressed,
                        is_directory: entry.is_directory,
                    })
                    .collect(),
                truncated: listing.truncated,
            },
            Err(error) => Response::Rejected { reason: error.to_string() },
        }
    }

    /// The rules, and what the schedule is doing right now.
    async fn list_bandwidth_rules(&self) -> Response {
        let rules = self.inner.rules.lock().await.clone();
        let now = crate::schedule::now();
        let from_a_rule = crate::schedule::in_force(now, &rules);
        let action = effective_action(&self.inner).await;

        Response::BandwidthRules {
            rules: rules
                .iter()
                .map(|rule| idm_ipc::BandwidthRuleView {
                    id: rule.id,
                    days: rule.days,
                    start_minute: rule.start_minute,
                    end_minute: rule.end_minute,
                    bytes_per_sec: match rule.action {
                        crate::schedule::Action::Limit(bytes) => bytes,
                        crate::schedule::Action::Stop => 0,
                    },
                    stop: rule.action == crate::schedule::Action::Stop,
                })
                .collect(),
            now: idm_ipc::ScheduleNow {
                bytes_per_sec: match action {
                    crate::schedule::Action::Limit(bytes) => bytes,
                    crate::schedule::Action::Stop => 0,
                },
                stopped: action == crate::schedule::Action::Stop,
                from_a_rule: from_a_rule.is_some(),
                changes_in: crate::schedule::next_change(now, &rules),
                wake_allowed: idm_core::win::power::wake_allowed(),
            },
        }
    }

    /// Adds a rule or replaces one, then puts the result into effect.
    #[allow(clippy::too_many_arguments)]
    async fn set_bandwidth_rule(
        &self,
        id: Option<i64>,
        days: u8,
        start_minute: u16,
        end_minute: u16,
        bytes_per_sec: u64,
        stop: bool,
    ) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_SCHEDULE_STORE.into() };
        };
        if let Err(reason) = crate::schedule::vet(days, start_minute, end_minute) {
            return Response::Rejected { reason };
        }

        if let Err(error) =
            store.upsert_bandwidth_rule(id, days, start_minute, end_minute, bytes_per_sec, stop)
        {
            return Response::Rejected { reason: error.to_string() };
        }

        self.reload_rules().await;
        self.list_bandwidth_rules().await
    }

    async fn remove_bandwidth_rule(&self, id: i64) -> Response {
        let Some(store) = self.inner.store.clone() else {
            return Response::Rejected { reason: NO_SCHEDULE_STORE.into() };
        };
        if let Err(error) = store.remove_bandwidth_rule(id) {
            return Response::Rejected { reason: error.to_string() };
        }

        self.reload_rules().await;
        self.list_bandwidth_rules().await
    }

    /// Re-reads the rules and puts whatever they now say into effect.
    ///
    /// Wholesale rather than patching the copy in memory, as the queues do:
    /// the table is small, and a mirror edited in two places is a mirror
    /// that can disagree with the thing it mirrors.
    async fn reload_rules(&self) {
        if let Some(store) = &self.inner.store {
            *self.inner.rules.lock().await = read_rules(store.as_ref());
        }
        // The task went to sleep on the old ones.
        self.inner.rules_changed.notify_one();
        // At once, rather than at the next boundary. Somebody who has just
        // written a rule covering this minute expects it to bite now, and
        // the task may be asleep for another ten.
        if apply_schedule(&self.inner).await {
            enforce_stop(&self.inner).await;
            pump(Arc::clone(&self.inner)).await;
        }
    }

    /// What is saved, never the passwords themselves.
    fn list_credentials(&self) -> Response {
        match crate::credentials::views(self.inner.vault.as_ref()) {
            Ok(entries) => Response::Credentials { entries },
            Err(reason) => Response::Rejected { reason },
        }
    }

    /// Saves one, replacing whatever was saved for the same thing.
    fn set_credential(
        &self,
        scope: idm_ipc::CredentialScope,
        username: String,
        password: idm_ipc::SecretString,
    ) -> Response {
        match crate::credentials::set(
            self.inner.vault.as_ref(),
            &scope,
            &username,
            password.expose(),
        ) {
            // Deliberately not logged, not even the target: "a password was
            // saved for example.com" in a log file is a fact about this
            // person that nothing here needs to keep.
            Ok(()) => Response::Pong,
            Err(reason) => Response::Rejected { reason },
        }
    }

    fn remove_credential(&self, scope: idm_ipc::CredentialScope) -> Response {
        match crate::credentials::remove(self.inner.vault.as_ref(), &scope) {
            Ok(()) => Response::Pong,
            Err(reason) => Response::Rejected { reason },
        }
    }

    /// What the app can run, and whether it has each already.
    fn list_sidecars() -> Response {
        Response::Sidecars { tools: crate::sidecars::views() }
    }

    /// Fetches one, verifies it and installs it.
    ///
    /// Takes no engine lock for the duration -- this is a hundred megabytes
    /// over somebody's connection, and every download and the window's own
    /// ticker have to keep running underneath it.
    async fn fetch_sidecar(name: String) -> Response {
        match crate::sidecars::fetch(&name).await {
            Ok(done) => {
                tracing::info!(%done, "installed a sidecar");
                Response::Pong
            }
            Err(reason) => Response::Rejected { reason },
        }
    }

    /// What the settings say right now.
    ///
    /// Public because the web interface's supervisor has to notice the
    /// switch being flipped, and reading them through a `Request` would
    /// mean a client name for something that is not a client.
    pub async fn settings(&self) -> Settings {
        self.inner.settings.lock().await.clone()
    }

    /// A line that rings when settings are next saved.
    ///
    /// For the supervisors that keep a side door — the web interface, the
    /// RPC endpoint — matching the switch in Settings. Waiting on this is
    /// what lets them sleep instead of re-reading the settings on a timer.
    pub fn settings_saved(&self) -> tokio::sync::watch::Receiver<()> {
        self.inner.settings_saved.subscribe()
    }

    async fn get_settings(&self) -> Response {
        Response::Settings(self.settings().await)
    }

    async fn set_settings(&self, settings: Settings) -> Response {
        // Only the desktop app and CLI may change settings. Letting the
        // browser side rewrite them would hand a web page the ability to turn
        // its own kill switch back on.
        // Vetted before anything is stored, while the person is still at the
        // screen: a folder that cannot be written to otherwise fails later,
        // mid-transfer, on a file that may have taken an hour.
        let mut settings = settings;
        match crate::folder::vet_download_dir(&settings.download_dir) {
            Ok(vetted) => settings.download_dir = vetted,
            Err(reason) => return Response::Rejected { reason },
        }

        // Same reasoning, and the same moment: a mistyped proxy otherwise
        // surfaces as every download failing to connect, which looks nothing
        // like the typo that caused it. Only checked when it is going to be
        // used, so a stale address left behind by switching back to System
        // is not an error.
        if settings.proxy == idm_ipc::ProxySetting::Manual {
            match crate::proxy::vet(&settings.proxy_address) {
                Ok(vetted) => settings.proxy_address = vetted,
                Err(reason) => return Response::Rejected { reason },
            }
        }

        // Same again, and the one check here that is a boundary rather than a
        // convenience: a hook is a program this process will launch, so the
        // rules about what it may be belong where they cannot be skipped.
        // Vetted against the folder that was just vetted above, so choosing
        // a hook and moving the download folder onto it in one save is
        // refused rather than half-applied.
        let downloads = crate::hook::landing_dirs(&settings.download_dir, &self.inner.output_dir);
        match crate::hook::vet(&settings.hook_program, &downloads) {
            Ok(vetted) => settings.hook_program = vetted,
            Err(reason) => return Response::Rejected { reason },
        }
        match crate::hook::vet_arguments(&settings.hook_arguments) {
            Ok(vetted) => settings.hook_arguments = vetted,
            Err(reason) => return Response::Rejected { reason },
        }

        // Same moment, same reason. A mistyped tracker cannot be reported
        // later: the torrent engine takes the list when it builds a session
        // and silently ignores whatever does not parse, so a typo would show
        // up as a torrent that finds fewer peers than it should -- with
        // nothing anywhere to connect that to the line that was wrong.
        match idm_torrent::vet_trackers(&settings.torrent_trackers) {
            Ok(vetted) => settings.torrent_trackers = vetted,
            Err(reason) => return Response::Rejected { reason },
        }

        settings.video_subtitles = settings.video_subtitles.trim().to_owned();
        if !crate::video::is_a_language(&settings.video_subtitles) {
            return Response::Rejected {
                reason: "a language for subtitles looks like en, or pt-BR".into(),
            };
        }
        settings.data_allowance_hours = settings.data_allowance_hours.clamp(1, 24 * 31);

        // The hidden list is plain text from the window. Capped and trimmed so
        // a settings file cannot be made to grow without bound, and
        // de-duplicated so hiding the same browser twice is the same as once.
        let mut seen = std::collections::HashSet::new();
        settings.hidden_browsers = settings
            .hidden_browsers
            .iter()
            .map(|name| name.trim().chars().take(64).collect::<String>())
            .filter(|name| !name.is_empty() && seen.insert(name.to_ascii_lowercase()))
            .take(64)
            .collect();

        let before = std::mem::replace(&mut *self.inner.settings.lock().await, settings.clone());
        // Changing one's mind about it is not only for next time.
        if before.post_action != settings.post_action {
            stand_down(&self.inner).await;
        }
        save_settings(&self.inner.settings_file, &settings);

        // Unconditionally, and through the schedule rather than straight
        // from the setting. This used to fire only when the number in the
        // settings had changed, which a schedule breaks both ways: a save
        // that changed something else would leave the schedule's limit
        // un-asserted, and a save that changed the number would write it
        // over a window that was supposed to be overriding it.
        //
        // Takes effect on the next read of every running download, not only
        // on the ones started afterwards — the usual reason for changing a
        // limit is that a download already running is in the way.
        apply_schedule(&self.inner).await;
        apply_upload_limit(&self.inner).await;
        // After the new settings are in place, so a supervisor woken by
        // this reads what was saved, never what it was replacing.
        let _ = self.inner.settings_saved.send(());
        Response::Settings(settings)
    }

    /// Cancels an armed shutdown, if one is counting down.
    async fn cancel_post_action(&self) -> Response {
        match self.inner.armed.lock().await.take() {
            Some(armed) => {
                armed.canceller.cancel();
                Response::Pong
            }
            None => Response::Rejected { reason: "nothing is armed".into() },
        }
    }

    /// What the machine is about to do, if anything.
    ///
    /// Clears the entry once the countdown has run out or been cancelled,
    /// so a banner cannot outlive the thing it is warning about -- which
    /// would be worse than no banner, since the one thing it offers is a
    /// button to stop something already done.
    async fn armed_action(&self) -> Response {
        let mut armed = self.inner.armed.lock().await;
        let view = match armed.as_ref() {
            Some(current) if !current.canceller.is_cancelled() => {
                let left = current.ends_at.saturating_duration_since(std::time::Instant::now());
                (!left.is_zero()).then(|| idm_ipc::ArmedView {
                    action: current.action.describe().to_owned(),
                    seconds_left: left.as_secs(),
                })
            }
            _ => None,
        };
        if view.is_none() {
            *armed = None;
        }
        Response::Armed { armed: view }
    }
}

/// Decides whether the queue has drained and, if so, arms the configured
/// action.
///
/// Only decides *when* to arm. The countdown, the cancellation window and the
/// only-on-success rule all live in `idm_core::win::power`, so the dangerous
/// part has one home and one set of tests.
async fn maybe_arm(inner: &Arc<Inner>) -> Option<(ArmedAction, bool)> {
    let settings = inner.settings.lock().await.clone();
    let action = match settings.post_action {
        PostActionSetting::Nothing => return None,
        PostActionSetting::ExitApp => PostAction::ExitApp,
        PostActionSetting::Sleep => PostAction::Sleep,
        PostActionSetting::Hibernate => PostAction::Hibernate,
        PostActionSetting::Shutdown => PostAction::Shutdown,
    };

    let jobs = inner.jobs.lock().await;
    if jobs.is_empty() {
        return None;
    }
    // Still working: arming now could suspend the machine mid-download.
    //
    // Seeding counts, and the day it did not would have been found the hard
    // way. A torrent that finishes leaves every job `Completed`, which also
    // satisfies `all_succeeded` below -- so with seeding switched on, the
    // last torrent finishing would have armed sleep or shutdown while it
    // was still in the swarm, and the machine would have gone down
    // mid-upload with the countdown looking perfectly reasonable.
    let busy = jobs.values().any(|job| {
        // Waiting for the network is not being finished.
        matches!(job.status.state, JobState::Queued | JobState::Running | JobState::Reconnecting)
            || job.status.torrent.as_ref().is_some_and(|view| view.seeding)
    });
    if busy {
        return None;
    }
    // Of the ones this run had anything to do with. A failure left on the
    // list since last week is not a reason to leave the machine on tonight.
    let all_succeeded = jobs
        .values()
        .filter(|job| job.stage != Stage::Idle || job.status.state != JobState::Failed)
        // Nor is one that is here already, or that somebody gave up on
        // themselves: both have been dealt with.
        .filter(|job| job.status.already.is_none())
        .filter(|job| !job.dismissed && job.status.state != JobState::Cancelled)
        .all(|job| job.status.state == JobState::Completed);
    drop(jobs);

    let armed = ArmedAction::new(
        action,
        std::time::Duration::from_secs(settings.post_action_countdown_secs),
    );
    // One that failed means nothing is going to happen, and a countdown on
    // screen would be to nothing.
    let shown = all_succeeded.then(|| Armed {
        canceller: armed.canceller(),
        action,
        ends_at: std::time::Instant::now() + armed.countdown(),
    });
    // Two downloads finishing together each come here. Only the last can be
    // called off from the window, so only the last may be running.
    if let Some(before) = std::mem::replace(&mut *inner.armed.lock().await, shown) {
        before.canceller.cancel();
    }
    Some((armed, all_succeeded))
}

/// A post-download action in its countdown.
struct Armed {
    canceller: Canceller,
    action: PostAction,
    /// When it fires. Kept as a deadline and turned into "seconds left" on
    /// the way out, so the number the window shows comes from one clock.
    ends_at: std::time::Instant,
}

/// Runs an armed action, reporting the countdown so the user can stop it.
async fn run_post_action(
    armed: ArmedAction,
    all_succeeded: bool,
    store: Option<Arc<idm_store::Store>>,
) {
    let action = armed.action();
    eprintln!(
        "All downloads finished. Will {} in {}s unless cancelled.",
        action.describe(),
        armed.countdown().as_secs()
    );

    // Before the countdown, not after: three of the four actions take the
    // machine away, and `armed.run` performs them itself -- by the time it
    // returns `Performed(Shutdown)`, Windows is already closing the process.
    // There is nothing left to write in any case, since an action only arms
    // once every download has landed, so a cancelled countdown has cost
    // nothing more than a checkpoint that was due anyway.
    if let Some(store) = &store
        && let Err(error) = store.checkpoint()
    {
        tracing::warn!(%error, "could not fold the database log back before the post-download action");
    }

    let mut last_announced = u64::MAX;
    let outcome = armed
        .run(&SystemPower, all_succeeded, |remaining| {
            // Announce each whole second once, not every 250 ms tick.
            let secs = remaining.as_secs();
            if secs != last_announced && secs % 10 == 0 {
                eprintln!("  {} in {secs}s...", action.describe());
                last_announced = secs;
            }
        })
        .await;

    match outcome {
        Ok(ActionOutcome::Performed(PostAction::ExitApp)) => {
            eprintln!("All downloads finished; closing.");
            std::process::exit(0);
        }
        Ok(ActionOutcome::Performed(done)) => tracing::info!(?done, "post-download action taken"),
        Ok(ActionOutcome::SkippedOnFailure) => {
            eprintln!("Not going to {} — something failed.", action.describe());
        }
        Ok(ActionOutcome::Cancelled) => eprintln!("Cancelled; staying on."),
        Ok(ActionOutcome::NotRequested) => {}
        Err(error) => eprintln!("could not {}: {error}", action.describe()),
    }
}

/// Where settings live, beside the endpoint file in the user profile.
pub fn settings_path() -> PathBuf {
    idm_ipc::endpoint_path().with_file_name("settings.json")
}

fn load_settings(path: &PathBuf) -> Settings {
    // A missing file means defaults, which are the safe ones: browser
    // integration on, no post-download action.
    let Ok(bytes) = std::fs::read(path) else {
        return Settings::default();
    };
    match serde_json::from_slice(&bytes) {
        Ok(settings) => settings,
        Err(error) => {
            // Said out loud. Falling back to defaults is the safe choice, but
            // a silent fallback is how this file's own values were discarded
            // on every start without anyone noticing.
            eprintln!(
                "warning: {} could not be read ({error}); using default settings",
                path.display()
            );
            Settings::default()
        }
    }
}

/// Said when a queue change arrives and there is nowhere to keep it.
///
/// The engine runs without the database on purpose -- a database that will
/// not open should cost a re-climbed ramp, never a download -- but a queue is
/// nothing if it does not survive a restart, so this is a refusal rather than
/// a queue that quietly forgets itself.
const NO_STORE: &str = "queues need the database, which could not be opened";

/// The same, for the schedule, and for the same reason: a rule that did not
/// survive a restart would be worse than no rule, because somebody would
/// have set it and believed it.
/// Said when a server will not serve part of a file.
///
/// Looking inside an archive that way would mean fetching all of it, which
/// is the opposite of what the feature is for.
const WHOLE_FILE_ONLY: &str =
    "that server will not send part of a file, so this would mean downloading all of it";

const NO_SCHEDULE_STORE: &str = "a download schedule needs the database, which could not be opened";

/// The bandwidth rules as the store holds them, in the form the schedule
/// module wants.
///
/// A failed read means no rules, which is the safe direction here in the
/// opposite sense to queues: no rules means downloads run unthrottled,
/// where an invented rule could stop them for hours with nothing on screen
/// explaining why.
fn read_rules(store: &idm_store::Store) -> Vec<crate::schedule::Rule> {
    match store.bandwidth_rules() {
        Ok(rules) => rules
            .into_iter()
            .map(|rule| crate::schedule::Rule {
                id: rule.id,
                days: rule.days,
                start_minute: rule.start_minute,
                end_minute: rule.end_minute,
                action: if rule.stop {
                    crate::schedule::Action::Stop
                } else {
                    crate::schedule::Action::Limit(rule.bytes_per_sec)
                },
            })
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "could not read the bandwidth schedule");
            Vec::new()
        }
    }
}

/// The queues as the store holds them, in the form the scheduler wants.
fn read_queues(store: &idm_store::Store) -> Vec<idm_store::Queue> {
    match store.queues() {
        Ok(queues) => queues,
        Err(error) => {
            // Empty means every download starts freely, which is the old
            // behaviour and the safe direction: the alternative would be
            // holding downloads back on the strength of a failed read.
            tracing::warn!(%error, "could not read the queues");
            Vec::new()
        }
    }
}

/// The limiter a download in this queue should sit inside.
///
/// The shared one when there is no queue, or when the queue has somehow no
/// limiter of its own -- which is the same thing as a queue with no limit,
/// and a safer answer than leaving the download outside the shared ceiling.
async fn queue_limiter(
    inner: &Arc<Inner>,
    queue: Option<i64>,
) -> Arc<idm_net::limiter::RateLimiter> {
    let Some(id) = queue else { return Arc::clone(&inner.limiter) };
    inner
        .queue_limiters
        .lock()
        .await
        .get(&id)
        .map_or_else(|| Arc::clone(&inner.limiter), Arc::clone)
}

/// What the scheduler needs out of the stored queues, and nothing more.
///
/// The two types are deliberately separate -- see `crate::queues::Queue` --
/// and this is the one place that maps between them.
fn for_scheduling(rows: &[idm_store::Queue]) -> Vec<crate::queues::Queue> {
    rows.iter()
        .map(|queue| crate::queues::Queue {
            id: queue.id,
            name: queue.name.clone(),
            max_concurrent: queue.max_concurrent,
            enabled: queue.enabled,
        })
        .collect()
}

fn save_settings(path: &PathBuf, settings: &Settings) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(settings) {
        let _ = std::fs::write(path, json);
    }
}

impl Handler for Engine {
    async fn handle(&self, client: &ClientInfo, request: Request) -> Response {
        // One check, before the dispatch, from one exhaustive match in the
        // protocol crate. It used to be a check inside each handler, which
        // meant three handlers that never took a client -- `RefreshUrl`,
        // `ResumeFromHistory` and `GetSettings` among them -- were open to
        // the browser and to the network by omission rather than by
        // decision. See `Request::local_only`.
        if let Some(what) = request.local_only()
            && !client.is_trusted()
        {
            return Response::Rejected { reason: format!("{} cannot {what}", client.described()) };
        }

        match request {
            Request::Ping => Response::Pong,
            Request::Enqueue(req) => self.enqueue_batch(client, req).await,
            Request::Status { id } => self.status(id).await,
            Request::Cancel { id } => self.cancel(id).await,
            Request::Dismiss { id } => self.dismiss(id).await,
            Request::Resume { id } => self.resume(id).await,
            Request::ResumeFromHistory { row_id, url } => self.resume_history(row_id, url).await,
            Request::Pause { id } => self.pause(id).await,
            Request::PauseAll => self.pause_all(|_| true).await,
            Request::ResumeAll => self.resume_all(|_, state| state == JobState::Paused).await,
            Request::PauseThese { ids } => self.pause_all(|id| ids.contains(&id)).await,
            Request::ResumeThese { ids } => {
                self.resume_all(|id, state| {
                    matches!(state, JobState::Paused | JobState::Failed) && ids.contains(&id)
                })
                .await
            }
            Request::Rename { id, filename } => self.rename(id, filename).await,
            Request::RefreshUrl { id, url, referrer, cookies } => {
                self.refresh_url(id, url, referrer, cookies).await
            }
            Request::RequestPairing { label, by_hand } => {
                self.request_pairing(client, label, by_hand).await
            }
            Request::PairingState => self.pairing_state(client).await,
            Request::ListPairings => self.list_pairings().await,
            Request::ApprovePairing { request_id } => self.approve_pairing(request_id).await,
            Request::DenyPairing { request_id } => self.deny_pairing(request_id).await,
            Request::RevokePairing { client_id } => self.revoke_pairing(client_id).await,
            Request::SetBrowserEnabled { client_id, enabled } => {
                self.set_browser_enabled(client_id, enabled).await
            }
            Request::ListQueues => self.list_queues().await,
            Request::SetQueue { name, max_concurrent } => {
                self.set_queue(name, max_concurrent).await
            }
            Request::EnableQueue { id, enabled } => self.enable_queue(id, enabled).await,
            Request::RemoveQueue { id } => self.remove_queue(id).await,
            Request::AssignQueue { id, queue } => self.assign_queue(id, queue).await,
            Request::GetSettings => self.get_settings().await,
            Request::SetSettings(settings) => self.set_settings(settings).await,
            Request::ChooseTorrentFiles { id, files } => self.choose_torrent_files(id, files).await,
            Request::StopSeeding { id } => self.stop_seeding(id).await,
            Request::SetJobLimit { id, bytes_per_sec } => {
                self.set_job_limit(id, bytes_per_sec).await
            }
            Request::SetQueueLimit { id, bytes_per_sec } => {
                self.set_queue_limit(id, bytes_per_sec).await
            }
            Request::CancelPostAction => self.cancel_post_action().await,
            Request::ArmedAction => self.armed_action().await,
            Request::DataAllowance => self.data_allowance().await,
            Request::Follow { url, words } => self.follow(url, words).await,
            Request::Unfollow { id } => self.unfollow(id).await,
            Request::ListFollows => self.list_follows().await,
            Request::CheckFollows => {
                for follow in self.inner.follows.lock().await.iter_mut() {
                    follow.checked = 0;
                }
                self.inner.follow_added.notify_one();
                self.list_follows().await
            }
            Request::TorrentPort => {
                // The session, not the setting. It does not exist until the
                // first torrent, and when it does exist the port it got may
                // not be the one that was asked for.
                //
                // Not waited for. The slot is held for as long as a session
                // takes to start, and every snapshot asks this: waiting
                // would freeze the whole window behind the first torrent.
                let session = self.inner.torrents.try_lock().ok().and_then(|slot| slot.clone());
                Response::TorrentPort {
                    port: session.as_ref().and_then(|session| session.listening_on()),
                    reached: session.is_some_and(|session| session.has_been_reached()),
                }
            }
            Request::ReorderJobs { order } => self.reorder_jobs(order).await,
            Request::TorrentDetails { id } => self.torrent_details(id).await,
            Request::FetchInOrder { id, file } => self.fetch_in_order(id, file).await,
            Request::PeekArchive { url } => self.peek_archive(url).await,
            Request::GrabLinks { url, follow } => self.grab_links(url, follow).await,
            Request::ExportList => self.export_list().await,
            Request::ImportList { name, text, queue } => {
                self.import_list(client, &name, &text, queue).await
            }
            Request::ListBandwidthRules => self.list_bandwidth_rules().await,
            Request::SetBandwidthRule {
                id,
                days,
                start_minute,
                end_minute,
                bytes_per_sec,
                stop,
            } => {
                self.set_bandwidth_rule(id, days, start_minute, end_minute, bytes_per_sec, stop)
                    .await
            }
            Request::RemoveBandwidthRule { id } => self.remove_bandwidth_rule(id).await,
            Request::ListCredentials => self.list_credentials(),
            Request::SetCredential { scope, username, password } => {
                self.set_credential(scope, username, password)
            }
            Request::RemoveCredential { scope } => self.remove_credential(scope),
            Request::ListSidecars => Self::list_sidecars(),
            Request::FetchSidecar { name } => Self::fetch_sidecar(name).await,
            Request::Hello { .. } => Response::Error { message: "already authenticated".into() },
        }
    }
}

/// Binds the endpoint and serves until the process ends.
pub async fn run(output_dir: PathBuf, max_connections: u32) -> Result<(), String> {
    std::fs::create_dir_all(&output_dir).map_err(|error| error.to_string())?;
    let server = IpcServer::bind().map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Handle::current();
    let engine = Engine::new(output_dir.clone(), max_connections, &runtime);

    let restored = engine.restore_interrupted().await.unfinished;
    if restored > 0 {
        eprintln!("picked up {restored} interrupted download(s)");
    }

    eprintln!("DivinePulse serving");
    eprintln!("  downloads -> {}", output_dir.display());
    eprintln!("  endpoint  -> {}", idm_ipc::endpoint_path().display());
    // The pipe name and token are deliberately not printed. The endpoint file
    // is readable only by this user; echoing the token to a terminal or a log
    // would widen that for no benefit.
    let _: &SessionToken = server.token();

    server.serve(engine).await.map_err(|error| error.to_string())
}

#[cfg(all(test, windows))]
mod careful_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> (tempfile::TempDir, Arc<Engine>) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::with_settings_file(
            dir.path().join("downloads"),
            8,
            dir.path().join("settings.json"),
        );
        (dir, engine)
    }

    /// An address that takes the call and never says a word, for a download
    /// that has to keep its slot for the length of a test.
    ///
    /// A dead address will not do: it is given up on within a second, and
    /// the download steps aside for the next one. A test that counted slots
    /// against one passed only while it was quicker than that.
    fn silent(name: &str) -> String {
        static ADDRESS: std::sync::OnceLock<std::net::SocketAddr> = std::sync::OnceLock::new();
        let address = ADDRESS.get_or_init(|| {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let mut calls = Vec::new();
                while let Ok((call, _)) = listener.accept() {
                    calls.push(call);
                }
            });
            address
        });
        format!("http://{address}/{name}")
    }

    /// Sets the concurrency limit through the same path the UI uses.
    async fn set_limit(engine: &Arc<Engine>, limit: u32) {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.max_concurrent_downloads = limit;
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
    }

    /// An engine sharing a caller-supplied store, so a restart can be
    /// staged by building a second engine over the same rows.
    fn engine_with_store(dir: &std::path::Path, store: Arc<idm_store::Store>) -> Arc<Engine> {
        Engine::with_parts(dir.join("downloads"), 8, dir.join("settings.json"), Some(store))
    }

    /// A sessionless stand-in in the slot, so these tests never open a
    /// socket or join a swarm.
    async fn parked_session(dir: &std::path::Path) -> Arc<idm_torrent::Torrents> {
        Arc::new(idm_torrent::Torrents::offline(dir, dir.to_path_buf()).await.unwrap())
    }

    /// A record the stall watchdog would look at, quiet for `quiet_for`.
    fn gone_quiet(url: &str, quiet_for: std::time::Duration) -> JobRecord {
        let config = DownloadConfig::new(url, std::path::PathBuf::from("D:\\Downloads"));
        let status = JobStatus {
            id: JobId(1),
            url: url.to_owned(),
            filename: "disk.iso".to_owned(),
            output_dir: "D:\\Downloads".to_owned(),
            state: JobState::Running,
            downloaded: 0,
            total: None,
            bytes_per_sec: 0.0,
            connections: 0,
            error: None,
            retry_in_secs: None,
            note: None,
            error_kind: None,
            queue: None,
            speed_limit: 0,
            position: 0,
            torrent: None,
            queue_name: None,
            already: None,
            can_rename: false,
        };
        JobRecord {
            status,
            abort: None,
            claimed: None,
            config: Box::new(config),
            waiting: false,
            queue: None,
            attempts: 0,
            last_progress: std::time::Instant::now() - quiet_for,
            stage: Stage::of(url),
            dismissed: false,
            picking: false,
            pick_by: None,
            torrent_files: None,
            video_at: None,
            made: None,
            signed_out: false,
            login_typed: false,
        }
    }

    #[test]
    fn a_torrent_is_never_declared_stalled() {
        // The bug this exists for: every torrent was aborted and retried
        // thirty seconds after it started, and then every thirty seconds
        // after that for its whole life. Both halves of a torrent address
        // are covered, because a magnet waiting on metadata is the case
        // that was being killed mid-lookup -- it has no peers, no bytes and
        // nothing to show for minutes at a time, which is exactly what this
        // watchdog was built to kill.
        let forever = STALL_AFTER * 10;
        for address in [
            "magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
            "https://releases.example.invalid/disk.iso.torrent",
            "D:\\keep\\disk.torrent",
        ] {
            assert!(
                !looks_stalled(&gone_quiet(address, forever)),
                "{address} is a torrent and retrying it does nothing"
            );
        }
    }

    #[test]
    fn an_ordinary_download_that_has_gone_quiet_still_is() {
        // The other half: fixing torrents must not switch the watchdog off.
        assert!(looks_stalled(&gone_quiet(
            "https://files.example.invalid/disk.iso",
            STALL_AFTER * 10
        )));
        assert!(
            !looks_stalled(&gone_quiet("https://files.example.invalid/disk.iso", ZERO)),
            "one that is still moving is not stalled"
        );

        let mut paused = gone_quiet("https://files.example.invalid/disk.iso", STALL_AFTER * 10);
        paused.status.state = JobState::Paused;
        assert!(!looks_stalled(&paused), "a download somebody paused is not a stall");
    }

    #[test]
    fn being_quiet_for_a_good_reason_is_not_a_stall() {
        // Every one of these would have been cut off and started again, for
        // ever, once the watchdog actually ran in the app.
        let forever = STALL_AFTER * 100;
        assert!(
            !looks_stalled(&gone_quiet("https://video.example.invalid/master.m3u8", forever)),
            "a stream reports a segment at a time and then joins them"
        );

        let mut scanning = gone_quiet("https://files.example.invalid/disk.zip", forever);
        scanning.stage = Stage::Finishing;
        assert!(!looks_stalled(&scanning), "a finished file being scanned moves no bytes");

        let mut checking = gone_quiet("https://files.example.invalid/disk.iso", forever);
        checking.status.downloaded = 5_000;
        checking.status.total = Some(5_000);
        assert!(!looks_stalled(&checking), "there is nothing left for it to receive");
        checking.status.downloaded = 4_999;
        assert!(looks_stalled(&checking), "one byte short is still waiting for it");
    }

    #[test]
    fn a_dead_link_does_not_keep_its_place_in_front_of_ones_never_tried() {
        // One at a time, two dead links at the top: they took turns with the
        // only slot for ever, and nothing below them was tried at all.
        let waiting = |place: i64, attempts: u32, downloaded: u64| {
            let mut job = gone_quiet("https://files.example.invalid/a.zip", STALL_AFTER);
            job.status.state = JobState::Queued;
            job.status.position = place;
            job.waiting = true;
            job.attempts = attempts;
            job.status.downloaded = downloaded;
            (JobId(place as u64), job)
        };
        let order = |jobs: Vec<(JobId, JobRecord)>| -> Vec<u64> {
            in_turn(&jobs.into_iter().collect()).into_iter().map(|(id, _)| id.0).collect()
        };

        assert_eq!(order(vec![waiting(1, 5, 0), waiting(2, 4, 0), waiting(3, 0, 0)]), [3, 2, 1]);
        assert_eq!(order(vec![waiting(1, 1, 0), waiting(2, 0, 0)]), [2, 1]);
        // One dropped connection does not cost a download its place.
        assert_eq!(order(vec![waiting(1, 1, 9000), waiting(2, 0, 0)]), [1, 2]);
    }

    #[test]
    fn a_server_that_is_slow_to_answer_is_given_longer_each_time() {
        let mut slow = gone_quiet("https://files.example.invalid/built.zip", STALL_AFTER);
        assert!(looks_stalled(&slow));
        slow.attempts = 1;
        assert!(!looks_stalled(&slow), "the second attempt waits longer than the first did");
        slow.attempts = u32::MAX;
        slow.last_progress = std::time::Instant::now() - STALL_AFTER * 10;
        assert!(looks_stalled(&slow), "but not for ever");
    }

    #[tokio::test]
    async fn a_size_nobody_stated_is_not_shown_as_zero() {
        let (_dir, engine) = engine();
        let id = JobId(1);
        let job = gone_quiet("https://files.example.invalid/made-to-order.zip", ZERO);
        engine.inner.jobs.lock().await.insert(id, job);
        let progress = Progress {
            durable: 5000,
            total: 0,
            rate_bps: 1000.0,
            connections: 1,
            elapsed: ZERO,
            settled: None,
        };
        record_progress(&engine.inner, id, &progress);
        let jobs = engine.inner.jobs.lock().await;
        assert_eq!(jobs[&id].status.total, None);
        assert_eq!(jobs[&id].status.downloaded, 5000);
    }

    #[tokio::test]
    async fn progress_over_ftp_counts_as_progress() {
        // `record_transfer` moved the figure on the card and not the clock
        // the watchdog reads, so a healthy FTP download looked dead.
        let (_dir, engine) = engine();
        let id = JobId(1);
        let quiet = gone_quiet("ftp://files.example.invalid/disk.iso", STALL_AFTER * 4);
        engine.inner.jobs.lock().await.insert(id, quiet);

        record_transfer(&engine.inner, id, 0, Some(1 << 20));
        assert!(looks_stalled(&engine.inner.jobs.lock().await[&id]), "nothing has arrived");
        record_transfer(&engine.inner, id, 4096, Some(1 << 20));
        assert!(!looks_stalled(&engine.inner.jobs.lock().await[&id]), "and now something has");
    }

    #[tokio::test]
    async fn a_download_that_is_moving_again_does_not_say_why_it_stopped() {
        // Half done, sixteen connections, 681 KB/s, and "Could not reach the
        // server" underneath in red: the retry had worked, and nothing took
        // the reason for it down.
        let (_dir, engine) = engine();
        let id = JobId(1);
        let mut job = gone_quiet("https://files.example.invalid/disk.zip", ZERO);
        job.status.downloaded = 600 << 20;
        engine.inner.jobs.lock().await.insert(id, job);
        schedule_retry(&engine.inner, id, Failure::stalled()).await;

        let said = async || {
            let jobs = engine.inner.jobs.lock().await;
            (jobs[&id].status.error.is_some(), jobs[&id].status.error_kind.is_some())
        };
        let at = |durable| Progress {
            durable,
            total: 1 << 30,
            rate_bps: 0.0,
            connections: 16,
            elapsed: ZERO,
            settled: None,
        };

        // Under way again with nothing to show for it yet: still the reason.
        set_state(&engine.inner, id, JobState::Running).await;
        record_progress(&engine.inner, id, &at(600 << 20));
        assert_eq!(said().await, (true, true));

        record_progress(&engine.inner, id, &at(601 << 20));
        assert_eq!(said().await, (false, false));
    }

    #[test]
    fn a_stream_that_begins_again_is_not_taken_to_have_recovered() {
        // It gets as far as the segment that fails every time. Were that to
        // clear the count, a broken one would be asked for every three
        // seconds for ever and keep the machine awake to do it.
        let mut job = gone_quiet("https://files.example.invalid/live.m3u8", ZERO);
        job.attempts = 5;
        job.status.downloaded = 9_000;
        job.status.error = Some("Connection interrupted".into());

        job.moved_to(1_000);
        assert!(job.status.error.is_some(), "it has only gone back to the beginning");
        job.moved_to(2_000);
        assert!(job.status.error.is_none());
        assert_eq!(job.attempts, 5);
    }

    #[tokio::test]
    async fn a_stop_window_leaves_a_finished_file_to_its_scan() {
        let (_dir, engine) = engine();
        let mut scanning = gone_quiet("https://files.example.invalid/disk.zip", ZERO);
        scanning.stage = Stage::Finishing;
        engine.inner.jobs.lock().await.insert(JobId(1), scanning);
        let fetching = gone_quiet("https://files.example.invalid/disk.iso", ZERO);
        engine.inner.jobs.lock().await.insert(JobId(2), fetching);

        *engine.inner.in_force.lock().await = crate::schedule::Action::Stop;
        enforce_stop(&engine.inner).await;

        let jobs = engine.inner.jobs.lock().await;
        assert_eq!(jobs[&JobId(1)].status.state, JobState::Running);
        assert_eq!(jobs[&JobId(2)].status.state, JobState::Queued);
        assert!(jobs[&JobId(2)].waiting, "so that the window ending starts it again");
    }

    const ZERO: std::time::Duration = std::time::Duration::ZERO;

    /// Progress of the shape a torrent reports.
    fn torrent_progress(downloaded: u64) -> idm_torrent::Progress {
        idm_torrent::Progress {
            phase: idm_torrent::Phase::Running,
            downloaded,
            total: Some(1 << 30),
            bytes_per_sec: 1_000_000.0,
            uploaded: 0,
            upload_bytes_per_sec: 0.0,
            peers: 7,
            seeders: 4,
            leechers: 3,
            known: 40,
            connecting: 2,
            eta: Some(std::time::Duration::from_secs(90)),
            file_progress: Vec::new(),
        }
    }

    #[tokio::test]
    async fn checking_the_disk_is_not_downloading() {
        let (_dir, engine) = engine();
        let id = JobId(1);
        let mut job =
            gone_quiet("magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678", ZERO);
        job.status.downloaded = 5 << 20;
        engine.inner.jobs.lock().await.insert(id, job);

        // Read to the end of the file, and nothing yet said about what is in it.
        let mut checking = torrent_progress(1 << 30);
        checking.phase = idm_torrent::Phase::Preparing;
        record_torrent(&engine.inner, id, &checking);
        {
            let jobs = engine.inner.jobs.lock().await;
            assert_eq!(jobs[&id].status.downloaded, 5 << 20, "an earlier run's figure stands");
            assert_eq!(jobs[&id].status.total, Some(1 << 30));
        }

        // And the answer is taken as it comes, down as well as up.
        record_torrent(&engine.inner, id, &torrent_progress(3 << 20));
        assert_eq!(engine.inner.jobs.lock().await[&id].status.downloaded, 3 << 20);
    }

    #[tokio::test]
    async fn progress_from_a_torrent_counts_as_progress() {
        // The other half of the stall fix. `last_progress` is the engine's
        // answer to "when did bytes last land", and for the whole of this
        // app's life a torrent never touched it -- the HTTP callback was the
        // only writer, so a torrent's timestamp stayed at whatever the job
        // was born with. The watchdog leaves torrents alone now regardless,
        // but a field that claims to mean something has to mean it.
        let (dir, engine) = engine();
        let _ = dir;
        let id = JobId(1);
        engine.inner.jobs.lock().await.insert(
            id,
            gone_quiet(
                "magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
                STALL_AFTER * 4,
            ),
        );

        // A lap that fetched nothing changes nothing: the figure is about
        // bytes landing, not about the poll having run.
        record_torrent(&engine.inner, id, &torrent_progress(0));
        {
            let jobs = engine.inner.jobs.lock().await;
            let job = jobs.get(&id).unwrap();
            assert!(
                job.last_progress.elapsed() >= STALL_AFTER,
                "no bytes arrived, so nothing should have been called progress"
            );
        }

        // A lap that did fetch something moves it, and clears the backoff
        // for the same reason the HTTP side does.
        record_torrent(&engine.inner, id, &torrent_progress(4 << 20));
        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).unwrap();
        assert!(
            job.last_progress.elapsed() < STALL_AFTER,
            "verified bytes arriving is progress and must say so"
        );
        assert_eq!(job.attempts, 0);
        assert_eq!(job.status.downloaded, 4 << 20);
        // Peers, on the field every other download uses for connections.
        assert_eq!(job.status.connections, 7);
    }

    /// A torrent of two real files, one missing from disk, already running
    /// in a session that touches no network.
    async fn a_running_torrent(engine: &Arc<Engine>, dir: &Path) -> (JobId, Vec<usize>) {
        let folder = dir.join("Two.Files");
        std::fs::create_dir_all(&folder).unwrap();
        // Bencode by hand: enough of a torrent to have two files in it, whose
        // pieces nothing on disk will ever match.
        let info = "d5:filesld6:lengthi20000e4:pathl5:a.mkveed6:lengthi20000e4:pathl5:b.mkveee\
                    4:name9:Two.Files12:piece lengthi16384e6:pieces60:"
            .to_owned()
            + &"0".repeat(60)
            + "e";
        let file = dir.join("two.torrent");
        std::fs::write(&file, format!("d4:info{info}e")).unwrap();

        let session = parked_session(dir).await;
        *engine.inner.torrents.lock().await = Some(Arc::clone(&session));
        let source = idm_torrent::Source::parse(file.to_str().unwrap()).unwrap();
        let listing = session.inspect(&source).await.unwrap();

        let id = JobId(engine.inner.next_id.fetch_add(1, Ordering::SeqCst));
        engine
            .inner
            .jobs
            .lock()
            .await
            .insert(id, gone_quiet(file.to_str().unwrap(), std::time::Duration::ZERO));
        publish_files(&engine.inner, id, &listing, false).await;
        let gate = Arc::new(Gate::new(Arc::clone(&engine.inner.limiter)));
        let started = session.start_listed(&listing, &folder, None, gate).await;
        let torrent = Arc::new(started.expect("should start"));
        for _ in 0..200 {
            if torrent.progress().phase != idm_torrent::Phase::Preparing {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        record_torrent(&engine.inner, id, &torrent.progress());
        engine.inner.live_torrents.lock().await.insert(id, torrent);
        (id, listing.files.iter().map(|file| file.index).collect())
    }

    #[tokio::test]
    async fn a_torrent_of_several_files_gets_a_folder_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let session = parked_session(dir.path()).await;
        let listing_of = async |body: &str| {
            let file = dir.path().join("t.torrent");
            std::fs::write(&file, body).unwrap();
            let source = idm_torrent::Source::parse(file.to_str().unwrap()).unwrap();
            session.inspect(&source).await.unwrap()
        };
        let video = Path::new("D:\\Downloads\\Video");

        let season = listing_of(
            "d4:infod5:filesld6:lengthi10e4:pathl5:a.mkveed6:lengthi10e4:pathl5:b.mkveee\
             4:name6:Season12:piece lengthi16384e6:pieces20:00000000000000000000ee",
        )
        .await;
        assert_eq!(folder_for(&season, video), video.join("Season"));

        let film = listing_of(
            "d4:infod6:lengthi10e4:name8:film.mkv12:piece lengthi16384e\
             6:pieces20:00000000000000000000ee",
        )
        .await;
        assert_eq!(folder_for(&film, video), video, "one file needs no folder around it");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn which_files_are_wanted_can_change_while_a_torrent_runs() {
        let (dir, engine) = engine();
        let (id, files) = a_running_torrent(&engine, dir.path()).await;

        let reply = engine
            .handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![files[1]] })
            .await;
        assert!(matches!(reply, Response::Status { .. }), "{reply:?}");

        let Response::TorrentDetails { details } =
            engine.handle(&desktop(), Request::TorrentDetails { id }).await
        else {
            panic!("a running torrent should have details");
        };
        let chosen: Vec<bool> = details.files.iter().map(|file| file.chosen).collect();
        assert_eq!(chosen, [false, true]);
        assert_eq!(
            engine.inner.jobs.lock().await.get(&id).unwrap().torrent_files,
            Some(vec![files[1]]),
            "a restart should come back to the new choice"
        );

        // Refused by the torrent engine, so not recorded as though it took.
        let reply =
            engine.handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![99] }).await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
        assert_eq!(
            engine.inner.jobs.lock().await.get(&id).unwrap().torrent_files,
            Some(vec![files[1]])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_file_can_be_fetched_from_the_front_and_let_go_again() {
        let (dir, engine) = engine();
        let (id, files) = a_running_torrent(&engine, dir.path()).await;

        let ask = async |file| engine.handle(&desktop(), Request::FetchInOrder { id, file }).await;
        let Response::TorrentDetails { details } = ask(Some(files[0])).await else {
            panic!("a wanted file should be accepted");
        };
        assert_eq!(details.in_order, Some(files[0]));
        // Asking for another moves on to it rather than adding a second.
        let Response::TorrentDetails { details } = ask(Some(files[1])).await else {
            panic!("a wanted file should be accepted");
        };
        assert_eq!(details.in_order, Some(files[1]));
        let Response::TorrentDetails { details } = ask(None).await else {
            panic!("letting go is always allowed");
        };
        assert_eq!(details.in_order, None);
        assert!(matches!(ask(Some(99)).await, Response::Rejected { .. }), "no such file");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_already_running_takes_a_speed_cap() {
        let (dir, engine) = engine();
        let (id, _) = a_running_torrent(&engine, dir.path()).await;
        let reply =
            engine.handle(&desktop(), Request::SetJobLimit { id, bytes_per_sec: 1 << 20 }).await;
        assert!(matches!(reply, Response::Status { .. }), "{reply:?}");
        assert_eq!(engine.inner.jobs.lock().await.get(&id).unwrap().status.speed_limit, 1 << 20);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_file_list_travels_only_while_it_is_being_asked_about() {
        let (dir, engine) = engine();
        let (id, _) = a_running_torrent(&engine, dir.path()).await;
        let view = |response| match response {
            Response::Status { jobs } => jobs[0].torrent.clone().unwrap(),
            other => panic!("expected a status, got {other:?}"),
        };
        let quiet = view(engine.status(Some(id)).await);
        assert!(quiet.files.is_empty(), "nobody asked");
        assert_eq!(quiet.file_count, 2);
        assert_eq!(quiet.choose_within_secs, None);

        {
            let mut jobs = engine.inner.jobs.lock().await;
            let job = jobs.get_mut(&id).unwrap();
            job.status.torrent.as_mut().unwrap().choosing = true;
            job.pick_by = Some(std::time::Instant::now() + PICK_TIMEOUT);
        }
        let asking = view(engine.status(Some(id)).await);
        assert_eq!(asking.files.len(), 2);
        assert!(asking.choose_within_secs.unwrap() > 200);

        // Pausing takes the question down with the task that asked it.
        engine.handle(&desktop(), Request::Pause { id }).await;
        assert!(!view(engine.status(Some(id)).await).choosing);
    }

    /// The ids in the order the engine reports them.
    async fn listed(engine: &Arc<Engine>) -> Vec<JobId> {
        match engine.handle(&desktop(), Request::Status { id: None }).await {
            Response::Status { jobs } => jobs.iter().map(|job| job.id).collect(),
            other => panic!("expected a status, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn downloads_are_listed_in_the_order_they_were_added() {
        let (_dir, engine) = engine();
        let mut added = Vec::new();
        for n in 0..12 {
            added.push(one_job(&engine, &format!("https://example.invalid/{n}.bin")).await);
        }
        for _ in 0..5 {
            assert_eq!(listed(&engine).await, added, "and the same every time it is asked");
        }
    }

    #[tokio::test]
    async fn a_dragged_download_starts_before_an_older_one() {
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;
        let running = one_job(&engine, &silent("a.bin")).await;
        let older = one_job(&engine, &silent("b.bin")).await;
        let newer = one_job(&engine, &silent("c.bin")).await;

        engine
            .handle(&desktop(), Request::ReorderJobs { order: vec![newer, running, older] })
            .await;
        assert_eq!(listed(&engine).await, [newer, running, older]);

        // The slot opens, however the first one ended.
        engine.handle(&desktop(), Request::Cancel { id: running }).await;
        let jobs = engine.inner.jobs.lock().await;
        assert!(!jobs.get(&newer).unwrap().waiting, "the one dragged up should have started");
        assert!(jobs.get(&older).unwrap().waiting, "and the older one should still be waiting");
    }

    async fn states(engine: &Arc<Engine>) -> Vec<JobState> {
        match engine.handle(&desktop(), Request::Status { id: None }).await {
            Response::Status { jobs } => jobs.iter().map(|job| job.state).collect(),
            other => panic!("expected a status, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pausing_everything_starts_nothing_in_its_place() {
        // One pause after another would let the next in line start each time.
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;
        let mut ids = Vec::new();
        for name in ["a", "b", "c"] {
            ids.push(one_job(&engine, &silent(name)).await);
        }

        engine.handle(&desktop(), Request::PauseAll).await;
        assert_eq!(states(&engine).await, [JobState::Paused; 3]);
        assert_eq!((engine.outstanding().await, engine.waiting().await), (0, 0));
        {
            let jobs = engine.inner.jobs.lock().await;
            assert!(ids[1..].iter().all(|id| jobs[id].stage == Stage::Idle), "none had a turn");
        }

        // And back, in the order they stand in rather than any other.
        let order = vec![ids[2], ids[0], ids[1]];
        engine.handle(&desktop(), Request::ReorderJobs { order }).await;
        engine.handle(&desktop(), Request::ResumeAll).await;
        assert_eq!((engine.outstanding().await, engine.waiting().await), (1, 2));
        assert!(!engine.inner.jobs.lock().await[&ids[2]].waiting, "the first in the list");
    }

    #[tokio::test]
    async fn the_ones_picked_out_stop_and_start_and_no_others() {
        let (_dir, engine) = engine();
        set_limit(&engine, 2).await;
        let mut ids = Vec::new();
        for name in ["a", "b", "c", "d"] {
            ids.push(one_job(&engine, &silent(name)).await);
        }

        // The slots go to the one that was left, and not to one that is about
        // to be stopped as well.
        let these = vec![ids[0], ids[1], ids[2]];
        engine.handle(&desktop(), Request::PauseThese { ids: these }).await;
        assert_eq!(states(&engine).await[..3], [JobState::Paused; 3]);
        {
            let jobs = engine.inner.jobs.lock().await;
            assert_eq!(jobs[&ids[2]].stage, Stage::Idle, "it had no turn in between");
            assert!(!jobs[&ids[3]].waiting, "and the one below it did");
        }

        // One that broke goes too, when it is asked for by hand.
        engine.inner.jobs.lock().await.get_mut(&ids[1]).unwrap().status.state = JobState::Failed;
        engine.handle(&desktop(), Request::ResumeThese { ids: vec![ids[1], ids[2]] }).await;
        assert_eq!(states(&engine).await[0], JobState::Paused);
        assert!(!states(&engine).await[1..].contains(&JobState::Paused));
        assert!(!states(&engine).await[1..].contains(&JobState::Failed));
    }

    async fn rename(engine: &Arc<Engine>, id: JobId, name: &str) -> Response {
        engine.handle(&desktop(), Request::Rename { id, filename: name.into() }).await
    }

    #[tokio::test]
    async fn a_waiting_download_takes_its_bytes_along_to_a_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let id = one_job(&engine, &silent("IMG_1.mp4")).await;
        let other = one_job(&engine, &silent("other.mp4")).await;
        engine.handle(&desktop(), Request::PauseAll).await;
        let folder = {
            let jobs = engine.inner.jobs.lock().await;
            assert!(jobs[&id].claimed.is_some());
            jobs[&id].config.output_dir.clone()
        };
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("IMG_1.mp4.idmpart"), b"half").unwrap();
        std::fs::write(folder.join("IMG_1.mp4.idmjrn"), b"journal").unwrap();

        // The extension is kept for whoever leaves it off.
        assert!(matches!(rename(&engine, id, "holiday").await, Response::Accepted { .. }));
        assert_eq!(std::fs::read(folder.join("holiday.mp4.idmpart")).unwrap(), b"half");
        assert!(folder.join("holiday.mp4.idmjrn").exists());
        assert!(!folder.join("IMG_1.mp4.idmpart").exists());
        {
            let jobs = engine.inner.jobs.lock().await;
            assert_eq!(jobs[&id].status.filename, "holiday.mp4");
            assert_eq!(jobs[&id].config.filename.as_deref(), Some("holiday.mp4"));
            assert_eq!(jobs[&id].claimed.as_deref(), Some(&*folder.join("holiday.mp4")));
        }
        // What a restart would go looking for.
        let names: Vec<String> =
            store.unfinished_jobs().unwrap().into_iter().map(|job| job.filename).collect();
        assert_eq!(names, ["holiday.mp4", "other.mp4"]);

        // Not over another download, nor over a file, however it is spelt.
        std::fs::write(folder.join("there.mp4"), b"").unwrap();
        for taken in ["other.mp4", "there.mp4", ".."] {
            let answer = rename(&engine, id, taken).await;
            assert!(matches!(answer, Response::Rejected { .. }), "{taken}: {answer:?}");
        }
        assert!(matches!(rename(&engine, id, "Holiday.mp4").await, Response::Accepted { .. }));
        // The old name is free again, and a folder is not a name.
        let answer = rename(&engine, other, "..\\..\\IMG_1.mp4").await;
        assert!(matches!(answer, Response::Accepted { .. }), "{answer:?}");
        assert_eq!(
            engine.inner.jobs.lock().await[&other].claimed.as_deref(),
            Some(&*folder.join("IMG_1.mp4"))
        );
        // Nor for a page to do.
        let theirs = Request::Rename { id, filename: "x.mp4".into() };
        assert!(matches!(engine.handle(&browser(), theirs).await, Response::Rejected { .. }));
    }

    #[test]
    fn what_something_else_names_is_not_offered_a_new_name() {
        let can = |url: &str, change: fn(&mut JobRecord)| {
            let mut job = gone_quiet(url, STALL_AFTER);
            change(&mut job);
            job.can_be_renamed()
        };
        let file = "https://example.invalid/disk.iso";
        assert!(can(file, |_| {}));
        assert!(can(file, |job| job.status.state = JobState::Paused));
        assert!(can(file, |job| job.status.state = JobState::Failed));
        assert!(!can("magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678", |_| {}));
        assert!(!can("https://example.invalid/live/index.m3u8", |job| job.stage = Stage::Idle));
        assert!(!can(file, |job| job.stage = Stage::Supervised), "yt-dlp has it");
        assert!(!can(file, |job| job.video_at = Some("D:\\a.mp4".into())));
        assert!(!can(file, |job| job.stage = Stage::Finishing));
        assert!(!can(file, |job| job.status.state = JobState::Completed));
    }

    #[test]
    fn the_top_speed_is_of_the_whole_download_and_not_its_last_minute() {
        let mut top = TopSpeed::default();
        top.saw(true, 50.0);
        for _ in 0..1000 {
            top.saw(true, 3.0);
        }
        // Paused, or between two attempts.
        top.saw(true, 0.0);
        assert_eq!((top.bytes_per_sec, top.run), (50.0, 1));
        // Over, and still there to be read; the next one starts from nothing.
        top.saw(false, 0.0);
        assert_eq!((top.bytes_per_sec, top.run), (50.0, 1));
        top.saw(true, 2.0);
        assert_eq!((top.bytes_per_sec, top.run), (2.0, 2));
    }

    #[tokio::test]
    async fn the_machine_is_woken_for_a_download_waiting_on_the_schedule() {
        let (_dir, engine) = engine();
        let inner = &engine.inner;
        // From now until a while from now, whatever time this is run at.
        let now = crate::schedule::now().minute_of_day;
        let day = crate::schedule::END_OF_DAY;
        *inner.rules.lock().await = vec![crate::schedule::Rule {
            id: 1,
            days: 0b0111_1111,
            start_minute: (now + day - 60) % day,
            end_minute: (now + 120) % day,
            action: crate::schedule::Action::Stop,
        }];
        *inner.in_force.lock().await = crate::schedule::Action::Stop;
        assert_eq!(when_to_wake(inner).await, None, "nothing is waiting");

        let id = one_job(&engine, &silent("a")).await;
        let at = when_to_wake(inner).await.expect("something is");
        let minutes = at.duration_since(std::time::SystemTime::now()).unwrap().as_secs() / 60;
        assert!((118..=120).contains(&minutes), "{minutes}");

        engine.handle(&desktop(), Request::Pause { id }).await;
        assert_eq!(when_to_wake(inner).await, None, "that one is waiting for a person");
        engine.handle(&desktop(), Request::Resume { id }).await;
        assert!(when_to_wake(inner).await.is_some());
        inner.settings.lock().await.wake_for_schedule = false;
        assert_eq!(when_to_wake(inner).await, None, "it was switched off");
    }

    #[tokio::test]
    async fn a_download_paused_as_it_starts_stays_paused() {
        // Straight after being handed its slot, over and over: the task has
        // been made and may not have run a line of itself yet.
        let (_dir, engine) = engine();
        for n in 0..50 {
            one_job(&engine, &silent(&format!("{n}.bin"))).await;
            engine.handle(&desktop(), Request::PauseAll).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(states(&engine).await.iter().all(|state| *state == JobState::Paused));
    }

    #[tokio::test]
    async fn pause_all_and_resume_all_leave_what_is_not_theirs() {
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;
        let mut ids = Vec::new();
        for name in ["scanning", "failed", "asking", "done", "going"] {
            ids.push(one_job(&engine, &silent(name)).await);
        }
        let set = async |id: JobId, state: JobState, stage: Stage| {
            let mut jobs = engine.inner.jobs.lock().await;
            let job = jobs.get_mut(&id).unwrap();
            job.status.state = state;
            job.stage = stage;
            job.waiting = false;
        };
        set(ids[0], JobState::Running, Stage::Finishing).await;
        set(ids[1], JobState::Failed, Stage::Idle).await;
        set(ids[2], JobState::Paused, Stage::Idle).await;
        engine.inner.jobs.lock().await.get_mut(&ids[2]).unwrap().status.already =
            Some(idm_ipc::AlreadyHave {
                when_ms: 1,
                path: "D:\\have.bin".into(),
                there: true,
                downloaded: true,
            });
        set(ids[3], JobState::Completed, Stage::Finishing).await;

        let others = [JobState::Running, JobState::Failed, JobState::Paused, JobState::Completed];
        engine.handle(&desktop(), Request::PauseAll).await;
        assert_eq!(states(&engine).await[..4], others);
        assert_eq!(states(&engine).await[4], JobState::Paused);

        engine.handle(&desktop(), Request::ResumeAll).await;
        assert_eq!(states(&engine).await[..4], others);
        assert_eq!(states(&engine).await[4], JobState::Queued);
        let jobs = engine.inner.jobs.lock().await;
        assert!(jobs[&ids[2]].status.already.is_some(), "the question is still there");
    }

    #[test]
    fn the_machine_stays_up_for_a_download_that_is_getting_somewhere() {
        let long = QUIET_TORRENT * 2;
        let magnet = "magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let file = "https://example.invalid/disk.iso";
        let with = |url: &str, quiet, change: fn(&mut JobRecord)| {
            let mut job = gone_quiet(url, quiet);
            change(&mut job);
            job.keeps_awake()
        };

        assert!(with(file, STALL_AFTER, |_| {}));
        assert!(with(magnet, STALL_AFTER, |_| {}));
        // Between one attempt and the next, which is still trying.
        assert!(with(file, long, |job| {
            job.status.state = JobState::Reconnecting;
            job.attempts = 3;
        }));
        // An hour's unpacking says nothing the whole time.
        assert!(with(magnet, long, |job| job.stage = Stage::Finishing));

        assert!(!with(magnet, long, |_| {}), "a torrent nobody has");
        assert!(!with(file, long, |job| job.attempts = VAIN_ATTEMPTS + 1), "a server that is gone");
        assert!(!with(magnet, STALL_AFTER, |job| job.picking = true), "waiting on a person");
        assert!(!with(file, STALL_AFTER, |job| {
            job.status.state = JobState::Queued;
            job.waiting = true;
        }));
        for over in [JobState::Paused, JobState::Completed, JobState::Failed, JobState::Cancelled] {
            let mut job = gone_quiet(file, STALL_AFTER);
            job.status.state = over;
            assert!(!job.keeps_awake(), "{over:?}");
        }
    }

    #[tokio::test]
    async fn anything_left_out_of_a_new_order_keeps_its_place_at_the_end() {
        // A download added while somebody was dragging is not in the order
        // they send, and must neither vanish nor jump the ones that are.
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;
        let mut ids = Vec::new();
        for n in 0..4 {
            ids.push(one_job(&engine, &format!("https://example.invalid/{n}.bin")).await);
        }
        let order = vec![ids[2], JobId(999), ids[0]];
        engine.handle(&desktop(), Request::ReorderJobs { order }).await;
        assert_eq!(listed(&engine).await, [ids[2], ids[0], ids[1], ids[3]]);
    }

    #[tokio::test]
    async fn the_order_survives_a_restart_and_a_change_of_queue() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let queue = store.upsert_queue("overnight", 1).unwrap();
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        set_limit(&engine, 1).await;
        let mut ids = Vec::new();
        for name in ["a", "b", "c"] {
            ids.push(one_job(&engine, &format!("https://example.invalid/{name}.bin")).await);
        }
        let order = vec![ids[2], ids[0], ids[1]];
        engine.handle(&desktop(), Request::ReorderJobs { order }).await;
        engine.handle(&desktop(), Request::AssignQueue { id: ids[2], queue: Some(queue) }).await;

        let names: Vec<String> =
            store.unfinished_jobs().unwrap().into_iter().map(|job| job.filename).collect();
        assert_eq!(names, ["c.bin", "a.bin", "b.bin"]);
    }

    #[tokio::test]
    async fn how_far_a_download_got_is_written_down_before_it_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let row = store
            .add_job(&idm_store::NewJob { url: "https://x.invalid/a".into(), ..Default::default() })
            .unwrap();
        let id = JobId(1);
        let mut job = gone_quiet("https://x.invalid/a", ZERO);
        job.status.downloaded = 4096;
        job.status.total = Some(8192);
        engine.inner.jobs.lock().await.insert(id, job);
        engine.inner.rows.lock().await.insert(id, row);

        write_progress(&engine.inner, None).await;
        let stored = store.job(row).unwrap().unwrap();
        assert_eq!((stored.downloaded, stored.total), (4096, Some(8192)));

        // A restored download that has not looked at its files yet knows
        // nothing, and must not write that over what is known.
        engine.inner.jobs.lock().await.get_mut(&id).unwrap().status.downloaded = 0;
        write_progress(&engine.inner, None).await;
        assert_eq!(store.job(row).unwrap().unwrap().downloaded, 4096);
    }

    #[tokio::test]
    async fn a_restored_torrent_keeps_its_hash() {
        // Which torrent a download is holding has to outlive the process,
        // because the startup sweep runs before that download has done
        // anything: it forgets every torrent no unfinished row claims, and a
        // row that forgot its hash across a restart would have its torrent
        // swept out from under it and re-hashed from scratch.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let hash = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

        let row = store
            .add_job(&idm_store::NewJob {
                url: "magnet:?xt=urn:btih:a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into(),
                filename: "Some.Release".into(),
                output_dir: dir.path().join("downloads").display().to_string(),
                total: Some(1 << 30),
                ..Default::default()
            })
            .unwrap();
        store.set_torrent_hash(row, hash).unwrap();
        store.set_job_state(row, idm_store::JobState::Running, None).unwrap();

        // The engine stops with that torrent still going.
        store.requeue_interrupted().unwrap();

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let _ = &engine;

        let unfinished = store.unfinished_jobs().unwrap();
        let restored = unfinished
            .iter()
            .find(|job| job.id == row)
            .expect("an unfinished torrent should come back");
        assert_eq!(
            restored.torrent_hash.as_deref(),
            Some(hash),
            "the sweep reads this to decide what to keep; losing it costs a full re-hash"
        );
    }

    /// Enqueues one download and hands back its id.
    async fn one_job(engine: &Arc<Engine>, url: &str) -> JobId {
        let request = DownloadRequest { url: url.into(), ..Default::default() };
        match engine.handle(&desktop(), Request::Enqueue(request)).await {
            Response::Accepted { id } => id,
            other => panic!("{other:?}"),
        }
    }

    /// Marks a job as a torrent that has finished and is still seeding.
    async fn now_seeding(engine: &Arc<Engine>, id: JobId) {
        let mut jobs = engine.inner.jobs.lock().await;
        let job = jobs.get_mut(&id).unwrap();
        job.waiting = false;
        job.status.state = JobState::Completed;
        job.status.torrent = Some(idm_ipc::TorrentView { seeding: true, ..Default::default() });
    }

    #[tokio::test]
    async fn the_machine_is_not_sent_to_sleep_while_a_torrent_is_seeding() {
        // The bug this guards is the expensive kind. A finished torrent
        // leaves every job `Completed`, which is both "nothing is running"
        // and "everything succeeded" -- so the post-download action would
        // have armed while the torrent was still in the swarm, and the
        // machine would have gone down mid-upload.
        let (_dir, engine) = engine();
        let id = one_job(&engine, "magnet:?xt=urn:btih:0123456789abcdef").await;

        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("{other:?}"),
        };
        settings.post_action = PostActionSetting::Sleep;
        engine.handle(&desktop(), Request::SetSettings(settings)).await;

        now_seeding(&engine, id).await;
        assert!(
            maybe_arm(&engine.inner).await.is_none(),
            "a seeding torrent is still working, and sleeping would cut it off"
        );

        // And once it stops seeding, the countdown is fair game again.
        if let Some(record) = engine.inner.jobs.lock().await.get_mut(&id)
            && let Some(view) = record.status.torrent.as_mut()
        {
            view.seeding = false;
        }
        assert!(maybe_arm(&engine.inner).await.is_some(), "nothing is working now");
    }

    #[tokio::test]
    async fn a_cap_on_one_download_takes_hold_without_restarting_it() {
        // The reason the limiter is retuned rather than replaced: the
        // running task holds a clone of that very `Arc`, so swapping the
        // config's copy would change nothing until the next start.
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/big.bin").await;

        let held = engine
            .inner
            .jobs
            .lock()
            .await
            .get(&id)
            .and_then(|job| job.config.fetch.limiter.clone())
            .expect("a job should be given a limiter of its own");
        assert_eq!(held.rate(), 0, "and no cap until one is asked for");

        let reply =
            engine.handle(&desktop(), Request::SetJobLimit { id, bytes_per_sec: 65_536 }).await;
        assert!(matches!(reply, Response::Status { .. }), "{reply:?}");

        assert_eq!(held.rate(), 65_536, "the limiter the task is holding was not retuned");
        let jobs = engine.inner.jobs.lock().await;
        assert_eq!(jobs.get(&id).unwrap().status.speed_limit, 65_536);
    }

    #[tokio::test]
    async fn a_cap_on_a_download_that_is_gone_is_refused() {
        let (_dir, engine) = engine();
        let reply = engine
            .handle(&desktop(), Request::SetJobLimit { id: JobId(999), bytes_per_sec: 1 })
            .await;
        let Response::Rejected { reason } = reply else { panic!("{reply:?}") };
        assert!(reason.contains("no such download"), "{reason}");
    }

    #[tokio::test]
    async fn a_login_typed_for_one_download_is_used_for_it() {
        // Nothing is saved for this site -- there is no vault in a test --
        // so without the typed pair nothing would be attached at all. That
        // it is attached is the whole of the feature.
        let (dir, engine) = engine();
        let mut config = idm_net::download::DownloadConfig::new(
            "https://example.invalid/private.bin",
            dir.path(),
        );
        assert!(config.http.auth.is_none());

        engine.attach_credential(&mut config, Some(("me".into(), "hunter2".into()))).await;
        assert!(config.http.auth.is_some(), "the typed login should have been used");
        assert!(config.fetch.auth.is_some(), "and the segment fetcher needs it too");
    }

    #[tokio::test]
    async fn half_a_login_is_not_a_login() {
        // A name with no password is somebody mid-keystroke. Sending it
        // would ask the server to refuse an empty secret, and the refusal
        // would look like the password being wrong.
        let (dir, engine) = engine();
        let mut config =
            idm_net::download::DownloadConfig::new("https://example.invalid/a.bin", dir.path());

        engine.attach_credential(&mut config, None).await;
        assert!(config.http.auth.is_none(), "nothing saved and nothing typed");
    }

    #[tokio::test]
    async fn stopping_something_that_is_not_seeding_is_refused() {
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;

        let reply = engine.handle(&desktop(), Request::StopSeeding { id }).await;
        let Response::Rejected { reason } = reply else { panic!("{reply:?}") };
        assert!(reason.contains("not seeding"), "{reason}");
    }

    #[tokio::test]
    async fn seeding_is_off_until_it_is_asked_for() {
        // The engine has always refused to seed on somebody's connection
        // unasked; the setting is the asking, and its default is what keeps
        // that promise for anyone who never opens Settings.
        let (_dir, engine) = engine();
        assert!(!Settings::default().seed_after_download);
        assert!(!seeding_wanted(&engine.inner).await);
    }

    #[tokio::test]
    async fn the_seeding_limit_makes_way_for_a_download_and_comes_back() {
        // It used to be settled once, when seeding began. A torrent started
        // after that was held to the seeding limit for as long as it took,
        // and one torrent sends to another in proportion to what it gets.
        let (dir, engine) = engine();
        {
            let mut settings = engine.inner.settings.lock().await;
            settings.seed_after_download = true;
            settings.seed_upload_limit_bytes_per_sec = 1 << 20;
            settings.seed_ratio_percent = 0;
            settings.seed_minutes = 0;
        }
        let (id, _) = a_running_torrent(&engine, dir.path()).await;
        let session = engine.inner.torrents.lock().await.clone().unwrap();
        let torrent = engine.inner.live_torrents.lock().await.get(&id).cloned().unwrap();
        let limited = |wanted: u64| {
            let session = Arc::clone(&session);
            async move {
                for _ in 0..200 {
                    if session.upload_limit() == wanted {
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                false
            }
        };

        engine.inner.jobs.lock().await.get_mut(&id).unwrap().status.state = JobState::Completed;
        begin_seeding(&engine.inner, id, torrent, Some(40000)).await;
        assert!(limited(1 << 20).await, "seeding alone, it keeps to the limit");

        // Put there by hand, since the engine would try to fetch a real one.
        let other = JobId(engine.inner.next_id.fetch_add(1, Ordering::SeqCst));
        let record = gone_quiet("magnet:?xt=urn:btih:0123", std::time::Duration::ZERO);
        engine.inner.jobs.lock().await.insert(other, record);
        let becomes = async |state| {
            let mut jobs = engine.inner.jobs.lock().await;
            let job = jobs.get_mut(&other).unwrap();
            job.status.state = state;
            job.status.torrent = Some(idm_ipc::TorrentView::default());
        };
        becomes(JobState::Running).await;
        assert!(limited(0).await, "a torrent is downloading beside it");
        becomes(JobState::Paused).await;
        assert!(limited(1 << 20).await, "and now none is");
    }

    #[tokio::test]
    async fn a_seeding_torrent_is_let_go_of_when_it_is_stopped() {
        let (dir, engine) = engine();
        *engine.inner.torrents.lock().await = Some(parked_session(dir.path()).await);
        let id = one_job(&engine, "magnet:?xt=urn:btih:0123456789abcdef").await;
        now_seeding(&engine, id).await;

        // Stand in for the watching task begun by `begin_seeding`.
        let watching = tokio::spawn(async { std::future::pending::<()>().await });
        engine.inner.seeders.lock().await.insert(id, watching.abort_handle());

        let reply = engine.handle(&desktop(), Request::StopSeeding { id }).await;
        assert!(matches!(reply, Response::Status { .. }), "{reply:?}");

        assert!(engine.inner.seeders.lock().await.is_empty(), "the watcher should be gone");
        let jobs = engine.inner.jobs.lock().await;
        let view = jobs.get(&id).unwrap().status.torrent.as_ref().unwrap();
        assert!(!view.seeding, "it should no longer say it is seeding");
        assert_eq!(view.seed_stops_in_secs, None);
    }

    #[tokio::test]
    async fn a_job_waiting_for_a_file_choice_holds_no_slot() {
        // The reason `picking` exists at all. A torrent sitting on a
        // question is not using the connection it was handed, and holding
        // a slot open while somebody reads a file list would stall
        // everything queued behind it.
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;

        {
            let mut jobs = engine.inner.jobs.lock().await;
            let job = jobs.get_mut(&id).unwrap();
            job.waiting = false;
            job.status.state = JobState::Running;
        }
        assert_eq!(engine.outstanding().await, 1, "a running job holds a slot");

        engine.inner.jobs.lock().await.get_mut(&id).unwrap().picking = true;
        assert_eq!(engine.outstanding().await, 0, "waiting on a person is not holding a slot");
    }

    #[tokio::test]
    async fn choosing_nothing_is_refused_rather_than_recorded() {
        // An empty list would start a torrent that fetches nothing and sits
        // at zero, which reads as a failure nobody caused.
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;

        let reply =
            engine.handle(&desktop(), Request::ChooseTorrentFiles { id, files: Vec::new() }).await;
        let Response::Rejected { reason } = reply else { panic!("{reply:?}") };
        assert!(reason.contains("at least one file"), "{reason}");
    }

    #[tokio::test]
    async fn answering_a_download_that_asked_nothing_is_refused() {
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;

        let reply =
            engine.handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![0] }).await;
        let Response::Rejected { reason } = reply else { panic!("{reply:?}") };
        assert!(reason.contains("not waiting"), "{reason}");
    }

    #[tokio::test]
    async fn a_choice_reaches_the_torrent_that_was_waiting_for_it() {
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;

        // Stand in for the torrent sitting inside `settle_files`.
        let (tell, told) = tokio::sync::oneshot::channel();
        engine.inner.pickers.lock().await.insert(id, tell);

        // Out of order and repeating itself, the way a list of ticked boxes
        // arrives; what is stored and sent on must be neither.
        let reply = engine
            .handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![2, 0, 2] })
            .await;
        assert!(matches!(reply, Response::Status { .. }), "{reply:?}");
        assert_eq!(told.await.unwrap(), vec![0, 2]);

        // And remembered, so a restart does not ask again or quietly fetch
        // the files that were left out.
        let jobs = engine.inner.jobs.lock().await;
        assert_eq!(jobs.get(&id).unwrap().torrent_files.as_deref(), Some(&[0usize, 2][..]));
    }

    #[tokio::test]
    async fn a_second_answer_finds_nothing_left_to_answer() {
        // The sender is good for one reply, so it is taken rather than
        // peeked at; a second request must not find a dead channel.
        let (_dir, engine) = engine();
        let id = one_job(&engine, "https://example.invalid/a.bin").await;
        let (tell, _told) = tokio::sync::oneshot::channel();
        engine.inner.pickers.lock().await.insert(id, tell);

        engine.handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![0] }).await;
        let again =
            engine.handle(&desktop(), Request::ChooseTorrentFiles { id, files: vec![1] }).await;
        let Response::Rejected { reason } = again else { panic!("{again:?}") };
        assert!(reason.contains("not waiting"), "{reason}");
    }

    #[test]
    fn a_stored_choice_that_does_not_parse_is_treated_as_no_choice() {
        // Rather than refusing to restore the download at all: the row may
        // have been written by a newer version, and asking again is a far
        // better answer than losing the job.
        assert_eq!(chosen_files(Some("[0,2]")), Some(vec![0, 2]));
        assert_eq!(chosen_files(Some("not json")), None);
        assert_eq!(chosen_files(Some("")), None);
        assert_eq!(chosen_files(None), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_torrent_session_is_put_away() {
        let (dir, engine) = engine();
        *engine.inner.torrents.lock().await = Some(parked_session(dir.path()).await);

        stop_torrents_when_idle(&engine.inner);
        tokio::time::sleep(TORRENT_LINGER * 2).await;

        assert!(
            engine.inner.torrents.lock().await.is_none(),
            "nothing is using the session, so the DHT and the listener should be gone"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_with_a_task_still_running_is_left_alone() {
        let (dir, engine) = engine();
        *engine.inner.torrents.lock().await = Some(parked_session(dir.path()).await);

        // A magnet in its metadata lookup: counted in, nothing in
        // `live_torrents` yet. Exactly the window a teardown must survive.
        let using = TorrentUse::begin(&engine.inner);
        stop_torrents_when_idle(&engine.inner);
        tokio::time::sleep(TORRENT_LINGER * 2).await;
        assert!(
            engine.inner.torrents.lock().await.is_some(),
            "a session must never be stopped under a task that was handed it"
        );

        // The guard leaving is what schedules the check that finally wins.
        drop(using);
        tokio::time::sleep(TORRENT_LINGER * 2).await;
        assert!(engine.inner.torrents.lock().await.is_none());
    }

    #[tokio::test]
    async fn saving_settings_rings_the_supervisors_line() {
        // The web and RPC supervisors sleep on this line instead of
        // polling, so a save that does not ring it is a switch nobody
        // comes to flip.
        let (_dir, engine) = engine();
        let saves = engine.settings_saved();
        assert!(!saves.has_changed().unwrap(), "nothing saved yet, nothing to wake for");

        set_limit(&engine, 3).await;
        assert!(saves.has_changed().unwrap(), "a save must wake the supervisors");
    }

    async fn set_resume_on_start(engine: &Arc<Engine>, resume: bool) {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.resume_on_start = resume;
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
    }

    /// Sets whether finished downloads are sorted into folders.
    async fn set_sorting(engine: &Arc<Engine>, sorting: bool) {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.sort_into_folders = sorting;
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
    }

    /// Queues a job that is going nowhere, to occupy the only slot.
    ///
    /// A job that starts has its config taken by the runner, so the only
    /// way to read the destination it was given is to keep it waiting.
    async fn occupy_the_slot(engine: &Arc<Engine>) {
        set_limit(engine, 1).await;
        engine.enqueue(&desktop(), request("http://127.0.0.1:9/filler.bin")).await;
    }

    /// The directory a queued job will write into.
    async fn output_dir_of(engine: &Arc<Engine>, id: JobId) -> String {
        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("the job should exist");
        job.config.output_dir.display().to_string()
    }

    fn browser() -> ClientInfo {
        ClientInfo { name: idm_ipc::BROWSER_CLIENT.to_owned(), client_id: Some("ext-1".to_owned()) }
    }

    fn remote() -> ClientInfo {
        ClientInfo { name: idm_ipc::REMOTE_CLIENT.to_owned(), client_id: None }
    }

    fn desktop() -> ClientInfo {
        ClientInfo { name: "desktop".to_owned(), client_id: None }
    }

    /// Walks a browser client through the approval flow.
    async fn pair(engine: &Engine, client: &ClientInfo) {
        let Response::PairingPending { request_id } =
            engine.request_pairing(client, "Test browser".into(), false).await
        else {
            panic!("a new client should land as pending");
        };
        engine.approve_pairing(request_id).await;
    }

    fn request(url: &str) -> DownloadRequest {
        DownloadRequest { url: url.into(), size_hint: Some(10 << 20), ..Default::default() }
    }

    #[test]
    fn a_suggested_filename_can_never_escape_the_output_directory() {
        let (_dir, engine) = engine();
        for hostile in ["../../evil.exe", r"..\..\evil.exe", "/etc/passwd", r"C:\Windows\x.dll"] {
            let mut req = request("https://example.invalid/a.bin");
            req.filename = Some(hostile.into());
            // Either refused outright, or reduced to a bare leaf name.
            if let Ok(name) = engine.vet(&req, 0, false) {
                assert!(!name.contains('/') && !name.contains('\\'), "{hostile} -> {name}");
                assert!(!name.contains(".."), "{hostile} -> {name}");
            }
        }
    }

    #[test]
    fn reserved_device_names_are_defused() {
        let (_dir, engine) = engine();
        let mut req = request("https://example.invalid/a.bin");
        req.filename = Some("CON".into());
        assert_eq!(engine.vet(&req, 0, false).unwrap(), "_CON");
    }

    #[test]
    fn a_name_from_the_address_is_told_from_one_somebody_chose() {
        let page = "https://www.youtube.com/watch?v=abc";
        assert!(named_after_address("watch", page));
        assert!(named_after_address("watch (3)", page), "the fourth of them");
        assert!(!named_after_address("Talk about buttons.mp4", page));
        assert!(!named_after_address("watch party (2)", page));
        assert!(named_after_address("clip (1).html", "https://x.invalid/clip.html"));
    }

    #[test]
    fn a_filename_is_derived_from_the_url_when_none_is_given() {
        let (_dir, engine) = engine();
        let name =
            engine.vet(&request("https://example.invalid/path/report.pdf?x=1"), 0, false).unwrap();
        assert_eq!(name, "report.pdf");
    }

    #[test]
    fn small_downloads_are_left_to_the_browser() {
        // Taking over a 100 KiB file costs a handover for no benefit.
        let (_dir, engine) = engine();
        let threshold = Settings::default().min_takeover_bytes;
        let mut req = request("https://example.invalid/small.bin");
        req.size_hint = Some(100 << 10);
        assert!(engine.vet(&req, threshold, false).is_err());

        req.size_hint = Some(50 << 20);
        assert!(engine.vet(&req, threshold, false).is_ok());
        // An unknown size is accepted; the probe will settle it.
        req.size_hint = None;
        assert!(engine.vet(&req, threshold, false).is_ok());
    }

    #[test]
    fn non_http_schemes_never_reach_the_engine() {
        let (_dir, engine) = engine();
        for hostile in ["file:///C:/secret", "data:text/plain,hi", "javascript:alert(1)"] {
            assert!(
                engine.vet(&request(hostile), 0, false).is_err(),
                "{hostile} should be refused"
            );
        }
    }

    #[test]
    fn a_magnet_link_is_named_after_itself_and_not_after_its_address() {
        // Taking the leaf of the address, which is what every other download
        // does, gives `download.bin` for every magnet there is: a magnet has
        // no path to take a leaf from.
        let (_dir, engine) = engine();
        let link = "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056\
                    &dn=Ubuntu+24.04.1+Desktop";
        assert_eq!(engine.vet(&request(link), 0, true).unwrap(), "Ubuntu 24.04.1 Desktop");
    }

    #[test]
    fn a_torrent_is_never_too_small_to_be_worth_taking_over() {
        // The takeover threshold measures the thing being fetched. A
        // `.torrent` is thirty kilobytes of bencode standing for however
        // large the swarm's files are, so measuring it refuses every torrent
        // a browser ever hands over -- the same trap a stream manifest sets.
        let (_dir, engine) = engine();
        let threshold = 10 << 20;

        for address in [
            "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056",
            "https://releases.example.org/ubuntu.iso.torrent",
        ] {
            let mut small = request(address);
            small.size_hint = Some(30 << 10);
            assert!(
                engine.vet(&small, threshold, true).is_ok(),
                "{address} should not be refused for being small"
            );
        }

        // And the threshold still does its job on an ordinary download.
        let mut small = request("https://example.invalid/tiny.bin");
        small.size_hint = Some(30 << 10);
        assert!(engine.vet(&small, threshold, true).is_err());
    }

    #[test]
    fn a_torrent_file_on_this_machine_is_only_for_the_app_to_name() {
        // `vet` is where the browser/app distinction is enforced for every
        // other local-ish address, and a path to a file is the one a page
        // must never be able to choose.
        let (_dir, engine) = engine();
        let path = r"D:\downloads\ubuntu.torrent";
        assert!(engine.vet(&request(path), 0, true).is_ok());
        assert!(engine.vet(&request(path), 0, false).is_err());
    }

    #[test]
    fn a_category_folder_is_not_nested_inside_itself_on_a_resume() {
        // A torrent is placed from what it contains, which is known only
        // after it starts. A job resumed from its stored row therefore
        // arrives with the folder it was already given -- and deciding again
        // without this would produce `Downloads/Video/Video`, then
        // `Downloads/Video/Video/Video`.
        assert_eq!(base_of(Path::new(r"D:\Downloads\Video")), PathBuf::from(r"D:\Downloads"));
        assert_eq!(base_of(Path::new(r"D:\Downloads")), PathBuf::from(r"D:\Downloads"));

        // Every folder the sorter can produce has to be recognised, or the
        // nesting comes back for whichever one was missed.
        for category in crate::category::all_categories() {
            let dir = PathBuf::from(r"D:\Downloads").join(category);
            assert_eq!(base_of(&dir), PathBuf::from(r"D:\Downloads"), "{category}");
        }

        // A folder of the user's own that merely happens to sit at the end
        // of the path is not a category and must not be stripped.
        assert_eq!(
            base_of(Path::new(r"D:\Downloads\Linux ISOs")),
            PathBuf::from(r"D:\Downloads\Linux ISOs")
        );
    }

    #[tokio::test]
    async fn status_reports_nothing_for_an_unknown_job() {
        let (_dir, engine) = engine();
        match engine.status(Some(JobId(999))).await {
            Response::Status { jobs } => assert!(jobs.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unpaired_browser_is_refused() {
        // The point of pairing: an extension that nobody approved gets
        // nothing, even though it holds a valid token.
        let (_dir, engine) = engine();
        match engine.enqueue(&browser(), request("https://example.invalid/a.bin")).await {
            Response::Rejected { reason } => assert!(reason.contains("not paired"), "{reason}"),
            other => panic!("an unpaired browser should be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pairing_request_is_never_self_approving() {
        let (_dir, engine) = engine();
        let client = browser();
        let reply = engine.request_pairing(&client, "Evil".into(), false).await;
        assert!(matches!(reply, Response::PairingPending { .. }), "{reply:?}");

        // Asking did not grant anything.
        match engine.enqueue(&client, request("https://example.invalid/a.bin")).await {
            Response::Rejected { .. } => {}
            other => panic!("still unpaired, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn asking_how_things_stand_asks_nobody_anything() {
        // It was a pairing request under another name, once a minute: it put
        // "state probe" on the screen for somebody to approve.
        let (_dir, engine) = engine();
        let client = browser();
        let stands = async |engine: &Engine| {
            let reply = engine.handle(&client, Request::PairingState).await;
            let Response::PairingState { enabled, paired, waiting } = reply else {
                panic!("{reply:?}")
            };
            (enabled, paired, waiting)
        };
        assert_eq!(stands(&engine).await, (true, false, false));
        assert!(engine.inner.pairings.lock().await.pending().is_empty());

        engine.request_pairing(&client, "Brave".into(), false).await;
        assert_eq!(stands(&engine).await, (true, false, true));

        pair(&engine, &client).await;
        assert_eq!(stands(&engine).await, (true, true, false));

        // Neither switch leaves it looking connected.
        engine.inner.settings.lock().await.browser_integration = false;
        assert_eq!(stands(&engine).await, (false, true, false));
        engine.inner.settings.lock().await.browser_integration = true;
        engine.set_browser_enabled("ext-1".into(), false).await;
        assert_eq!(stands(&engine).await, (false, true, false));
    }

    #[tokio::test]
    async fn a_browser_cannot_approve_or_enumerate_pairings() {
        let (_dir, engine) = engine();
        let client = browser();
        let Response::PairingPending { request_id } =
            engine.request_pairing(&client, "Chrome".into(), false).await
        else {
            panic!("expected pending")
        };

        // Approving itself would defeat the whole mechanism. Through
        // `handle`, not the method: the refusal now sits in front of the
        // dispatch, so calling the method is not the path a client takes.
        let approving = Request::ApprovePairing { request_id: request_id.clone() };
        let self_approval = engine.handle(&client, approving).await;
        assert!(matches!(self_approval, Response::Rejected { .. }), "{self_approval:?}");
        // And it must not get to see what else is connected.
        assert!(matches!(
            engine.handle(&client, Request::ListPairings).await,
            Response::Rejected { .. }
        ));

        // The app can.
        assert!(matches!(
            engine.handle(&desktop(), Request::ApprovePairing { request_id }).await,
            Response::PairingApproved
        ));
    }

    #[tokio::test]
    async fn revoking_stops_an_extension_immediately() {
        let (_dir, engine) = engine();
        let client = browser();
        pair(&engine, &client).await;
        assert!(matches!(
            engine.enqueue(&client, request("https://example.invalid/a.bin")).await,
            Response::Accepted { .. }
        ));

        engine.revoke_pairing("ext-1".into()).await;
        match engine.enqueue(&client, request("https://example.invalid/a.bin")).await {
            Response::Rejected { reason } => assert!(reason.contains("not paired"), "{reason}"),
            other => panic!("a revoked client should be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_browser_switched_off_is_refused_but_stays_paired() {
        // Off is not the same as revoked. Revoking is a decision about trust
        // and has to be re-approved; "not today" must not cost that.
        let (_dir, engine) = engine();
        let client = browser();
        pair(&engine, &client).await;

        assert!(matches!(engine.set_browser_enabled("ext-1".into(), false).await, Response::Pong));
        match engine.enqueue(&client, request("https://example.invalid/a.bin")).await {
            Response::Rejected { reason } => assert!(reason.contains("switched off"), "{reason}"),
            other => panic!("a switched-off browser should be refused, got {other:?}"),
        }

        // Still approved: the pairing list has it, and switching it back on
        // needs nothing from the extension.
        let Response::Pairings { paired, .. } =
            engine.handle(&desktop(), Request::ListPairings).await
        else {
            panic!("expected the pairings");
        };
        assert_eq!(paired.len(), 1, "it must still be paired");
        assert!(!paired[0].enabled);

        engine.set_browser_enabled("ext-1".into(), true).await;
        assert!(matches!(
            engine.enqueue(&client, request("https://example.invalid/a.bin")).await,
            Response::Accepted { .. }
        ));
    }

    #[tokio::test]
    async fn a_greeting_from_a_switched_off_browser_says_so() {
        // The extension's greeting doubles as its status check. If a
        // switched-off browser were told "approved" it would report
        // connected while every download it handed over was declined.
        let (_dir, engine) = engine();
        let client = browser();
        pair(&engine, &client).await;
        engine.set_browser_enabled("ext-1".into(), false).await;

        let reply = engine.request_pairing(&client, "Chrome on this PC".into(), false).await;
        match reply {
            Response::Rejected { reason } => assert!(reason.contains("switched off"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_browser_cannot_switch_itself_back_on() {
        let (_dir, engine) = engine();
        let client = browser();
        pair(&engine, &client).await;
        engine.set_browser_enabled("ext-1".into(), false).await;

        let reply = engine
            .handle(
                &client,
                Request::SetBrowserEnabled { client_id: "ext-1".into(), enabled: true },
            )
            .await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
        assert!(
            matches!(
                engine.enqueue(&client, request("https://example.invalid/a.bin")).await,
                Response::Rejected { .. }
            ),
            "and it must still be off"
        );
    }

    #[tokio::test]
    async fn switching_off_a_browser_that_is_not_paired_is_refused() {
        let (_dir, engine) = engine();
        let reply = engine.set_browser_enabled("nobody".into(), false).await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
    }

    #[tokio::test]
    async fn the_switch_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let make = || {
            Engine::with_settings_file(
                dir.path().join("downloads"),
                8,
                dir.path().join("settings.json"),
            )
        };

        let first = make();
        pair(&first, &browser()).await;
        first.set_browser_enabled("ext-1".into(), false).await;
        drop(first);

        let second = make();
        assert!(
            matches!(
                second.enqueue(&browser(), request("https://example.invalid/a.bin")).await,
                Response::Rejected { .. }
            ),
            "a browser switched off must still be off after a restart"
        );
    }

    #[tokio::test]
    async fn a_pairing_written_before_the_switch_existed_still_works() {
        // pairings.json from an earlier version has no `enabled`. Treating
        // that as off would silently stop every already-paired browser.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pairings.json"),
            r#"{"paired":[{"client_id":"ext-1","label":"Chrome on this PC","paired_at_unix":1}]}"#,
        )
        .unwrap();
        let engine = Engine::with_settings_file(
            dir.path().join("downloads"),
            8,
            dir.path().join("settings.json"),
        );
        assert!(matches!(
            engine.enqueue(&browser(), request("https://example.invalid/a.bin")).await,
            Response::Accepted { .. }
        ));
    }

    #[tokio::test]
    async fn hidden_browsers_are_kept_trimmed_and_capped() {
        let (_dir, engine) = engine();
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.hidden_browsers = vec![
            " Firefox ".into(),
            "firefox".into(), // the same one again, differently cased
            "".into(),
            "x".repeat(500),
        ];
        let Response::Settings(saved) =
            engine.handle(&desktop(), Request::SetSettings(settings)).await
        else {
            panic!("expected settings back");
        };
        assert_eq!(saved.hidden_browsers[0], "Firefox");
        assert_eq!(saved.hidden_browsers.len(), 2, "{:?}", saved.hidden_browsers);
        assert_eq!(saved.hidden_browsers[1].len(), 64, "a name is cut to a sane length");

        let mut many = saved;
        many.hidden_browsers = (0..200).map(|n| format!("browser-{n}")).collect();
        let Response::Settings(capped) =
            engine.handle(&desktop(), Request::SetSettings(many)).await
        else {
            panic!("expected settings back");
        };
        assert_eq!(capped.hidden_browsers.len(), 64);
    }

    #[tokio::test]
    async fn a_client_that_will_not_identify_itself_cannot_pair() {
        let (_dir, engine) = engine();
        let anonymous = ClientInfo { name: idm_ipc::BROWSER_CLIENT.to_owned(), client_id: None };
        let reply = engine.request_pairing(&anonymous, "Mystery".into(), false).await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
    }

    #[tokio::test]
    async fn the_kill_switch_blocks_the_browser_but_not_the_app() {
        let (_dir, engine) = engine();
        let req = request("https://example.invalid/big.bin");
        pair(&engine, &browser()).await;

        // On by default, so a paired browser works.
        let accepted = engine.enqueue(&browser(), req.clone()).await;
        assert!(matches!(accepted, Response::Accepted { .. }), "{accepted:?}");

        let off = Settings { browser_integration: false, ..Settings::default() };
        assert!(matches!(engine.set_settings(off).await, Response::Settings(_)));

        match engine.enqueue(&browser(), req.clone()).await {
            Response::Rejected { reason } => assert!(reason.contains("switched off"), "{reason}"),
            other => panic!("the browser should be blocked, got {other:?}"),
        }
        // The app and CLI are unaffected: the switch is about the browser
        // handover, not about downloading.
        let still_works = engine.enqueue(&desktop(), req).await;
        assert!(matches!(still_works, Response::Accepted { .. }), "{still_works:?}");
    }

    #[tokio::test]
    async fn the_browser_cannot_switch_its_own_integration_back_on() {
        // Otherwise the control is worthless: what the user turned off could
        // turn itself back on.
        let (_dir, engine) = engine();
        let off = Settings { browser_integration: false, ..Settings::default() };
        engine.set_settings(off).await;

        let on = Settings { browser_integration: true, ..Settings::default() };
        assert!(matches!(
            engine.handle(&browser(), Request::SetSettings(on)).await,
            Response::Rejected { .. }
        ));

        match engine.get_settings().await {
            Response::Settings(current) => assert!(!current.browser_integration),
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Everything the engine stored is everything it loads back.
    ///
    /// The whole struct, compared field for field, rather than the two
    /// fields this used to name. Naming them meant a setting the write path
    /// quietly dropped still passed, and so did every setting added
    /// afterwards -- the test could only ever check what somebody
    /// remembered to add to it, which for a struct that grows is the wrong
    /// shape of test.
    ///
    /// What is compared is what was *sent* against what came back after the
    /// restart, with three fields taken out of the comparison by name:
    /// `download_dir`, `proxy_address` and `hook_program` are each
    /// deliberately normalised on the way in, so demanding them back
    /// verbatim would be asserting that normalisation does not happen.
    ///
    /// The first version of this compared stored against loaded instead --
    /// read the settings back before the restart, and compare that to what
    /// came back after. That sidesteps normalisation neatly and is wrong: a
    /// field dropped on the way *in* is already missing from the
    /// before-restart reading, so both sides agree and the test passes. It
    /// was checked by making the write path reset `video_quality`, and it
    /// passed. Sent against loaded catches that and the loss in between.
    ///
    /// The comparison goes through JSON rather than naming fields, so a
    /// setting added later is compared without anybody remembering to add
    /// it here. The three exclusions are the only list, and they are the
    /// three the engine documents normalising.
    #[tokio::test]
    async fn settings_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");

        // Every field away from its default, so none of them is being
        // checked against the value it would have had anyway. The hook is
        // this test binary: `hook::vet` wants a real executable, and the
        // only one certain to exist here is the one running.
        let changed = Settings {
            browser_integration: false,
            post_action: PostActionSetting::Shutdown,
            post_action_countdown_secs: 17,
            min_takeover_bytes: 4321,
            resume_on_start: false,
            start_with_windows: true,
            auto_update: false,
            sort_into_folders: false,
            wake_for_schedule: false,
            speed_limit_bytes_per_sec: 1_000_000,
            torrent_port: 6881,
            torrent_forward_port: false,
            use_every_line: true,
            torrent_utp: false,
            torrent_trackers: vec!["udp://tracker.example.invalid:6969/announce".to_owned()],
            seed_after_download: true,
            seed_ratio_percent: 250,
            seed_minutes: 45,
            seed_upload_limit_bytes_per_sec: 256_000,
            max_concurrent_downloads: 9,
            download_dir: dir.path().display().to_string(),
            hidden_browsers: vec!["Firefox".to_owned()],
            video_quality: idm_ipc::protocol::VideoQuality::UpTo720,
            video_subtitles: "pt-BR".to_owned(),
            data_allowance_bytes: 5_000_000_000,
            data_allowance_hours: 720,
            watch_clipboard: true,
            proxy: idm_ipc::ProxySetting::Manual,
            proxy_address: "http://127.0.0.1:3128".to_owned(),
            scan_downloads: false,
            hook_program: std::env::current_exe()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            hook_arguments: vec!["--quiet".to_owned()],
            extract_zips: true,
            web_interface: true,
            web_port: 9123,
            rpc_interface: true,
            rpc_port: 9124,
        };

        {
            let engine = Engine::with_settings_file(dir.path().into(), 8, file.clone());
            let answer = engine.set_settings(changed.clone()).await;
            assert!(
                !matches!(answer, Response::Rejected { .. }),
                "the engine should accept these: {answer:?}",
            );
        }

        let reopened = Engine::with_settings_file(dir.path().into(), 8, file);
        let loaded = match reopened.get_settings().await {
            Response::Settings(settings) => settings,
            other => panic!("unexpected {other:?}"),
        };

        /// The three the engine normalises on the way in. Nothing else may
        /// join this list without a reason written next to it.
        const NORMALISED: [&str; 3] = ["download_dir", "proxy_address", "hook_program"];

        let strip = |settings: &Settings| -> serde_json::Map<String, serde_json::Value> {
            let mut map = match serde_json::to_value(settings).expect("settings are JSON") {
                serde_json::Value::Object(map) => map,
                other => panic!("settings should be an object, got {other:?}"),
            };
            for field in NORMALISED {
                assert!(map.remove(field).is_some(), "{field} is no longer a setting");
            }
            map
        };

        let sent = strip(&changed);
        let back = strip(&loaded);

        // Field by field, so a failure names the setting rather than
        // printing two objects and leaving somebody to diff them by eye.
        for (field, value) in &sent {
            assert_eq!(
                back.get(field),
                Some(value),
                "{field} did not survive a restart: sent {value}, got back {:?}",
                back.get(field),
            );
        }
        assert_eq!(sent.len(), back.len(), "the two have different fields");

        // The guard against all of that passing because nothing was
        // actually changed from the defaults.
        let defaults = strip(&Settings::default());
        assert!(
            sent.iter().all(|(field, value)| defaults.get(field) != Some(value)),
            "every compared field should differ from its default, or it proves nothing",
        );

        // And the three left out are still checked for having arrived at
        // all, just not for being unchanged by the vetting.
        assert_eq!(loaded.hook_arguments, changed.hook_arguments);
        assert!(!loaded.download_dir.is_empty(), "the download folder was lost");
        assert!(!loaded.proxy_address.is_empty(), "the proxy address was lost");
        assert!(!loaded.hook_program.is_empty(), "the hook program was lost");
    }

    #[tokio::test]
    async fn defaults_are_the_safe_ones() {
        let (_dir, engine) = engine();
        match engine.get_settings().await {
            Response::Settings(settings) => {
                assert!(settings.browser_integration, "integration should work out of the box");
                assert_eq!(
                    settings.post_action,
                    PostActionSetting::Nothing,
                    "nothing should ever shut a machine down unless asked"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_post_action_is_armed_while_work_is_outstanding() {
        let (_dir, engine) = engine();
        let shutdown = Settings { post_action: PostActionSetting::Shutdown, ..Settings::default() };
        engine.set_settings(shutdown).await;

        // Exercises the same function the download task calls, so the test
        // covers the real path rather than a wrapper written for it.
        assert!(maybe_arm(&engine.inner).await.is_none(), "nothing queued, nothing to arm");

        // Queued but unfinished: arming here could suspend the machine
        // mid-download.
        engine.enqueue(&desktop(), request("https://example.invalid/a.bin")).await;
        assert!(
            maybe_arm(&engine.inner).await.is_none(),
            "must not arm while a download is still running"
        );
    }

    /// Reads the settings out, lets the caller change them, puts them back.
    async fn put_settings(engine: &Arc<Engine>, change: impl FnOnce(&mut Settings)) -> Response {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        change(&mut settings);
        engine.handle(&desktop(), Request::SetSettings(settings)).await
    }

    #[tokio::test]
    async fn a_proxy_address_carrying_a_password_is_refused() {
        // The unit tests cover the vetting; this covers it being *wired in*,
        // which is the half that silently stops working.
        let (_dir, engine) = engine();
        let reply = put_settings(&engine, |settings| {
            settings.proxy = idm_ipc::ProxySetting::Manual;
            settings.proxy_address = "http://someone:hunter2@127.0.0.1:3128".into();
        })
        .await;

        match reply {
            Response::Rejected { reason } => {
                assert!(reason.contains("kept in the clear"), "should say why: {reason}");
                assert!(
                    reason.contains("Saved passwords"),
                    "and where it should go instead: {reason}",
                );
            }
            other => panic!("a password in a proxy address should be refused, got {other:?}"),
        }

        // And nothing was kept from the refused change.
        match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => {
                assert_eq!(settings.proxy, idm_ipc::ProxySetting::System);
                assert_eq!(settings.proxy_address, "");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_usable_proxy_is_accepted_and_kept() {
        let (_dir, engine) = engine();
        let reply = put_settings(&engine, |settings| {
            settings.proxy = idm_ipc::ProxySetting::Manual;
            settings.proxy_address = "  socks5://127.0.0.1:1080  ".into();
        })
        .await;
        assert!(!matches!(reply, Response::Rejected { .. }), "should be accepted: {reply:?}");

        match engine.handle(&desktop(), Request::GetSettings).await {
            // Tidied on the way in, so what comes back is what will be used.
            Response::Settings(settings) => {
                assert_eq!(settings.proxy_address, "socks5://127.0.0.1:1080");
                assert_eq!(
                    crate::proxy::mode(&settings),
                    crate::proxy::ProxyMode::Manual("socks5://127.0.0.1:1080".to_owned())
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_address_left_behind_does_not_block_going_back_to_the_system_proxy() {
        // Switching away from Manual must not be refused by whatever is
        // still sitting in the address box -- including something invalid
        // that was never accepted in the first place.
        let (_dir, engine) = engine();
        let reply = put_settings(&engine, |settings| {
            settings.proxy = idm_ipc::ProxySetting::System;
            settings.proxy_address = "nonsense".into();
        })
        .await;
        assert!(!matches!(reply, Response::Rejected { .. }), "should be accepted: {reply:?}");
    }

    #[tokio::test]
    async fn cancelling_a_post_action_with_none_armed_is_refused() {
        let (_dir, engine) = engine();
        assert!(matches!(engine.cancel_post_action().await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn cancelling_an_unknown_job_is_refused_not_panicked() {
        let (_dir, engine) = engine();
        assert!(matches!(engine.cancel(JobId(42)).await, Response::Rejected { .. }));
    }

    /// An engine with a database of its own, which queues need.
    ///
    /// Never the real one: `Engine::new` opens the live database in
    /// `%LOCALAPPDATA%`, and a test that wrote queues into it would leave
    /// them in the running app.
    /// Arms an action directly, the way `maybe_arm` does, without having to
    /// finish a real download first.
    async fn arm(
        engine: &Arc<Engine>,
        action: PostAction,
        countdown: std::time::Duration,
    ) -> ArmedAction {
        let armed = ArmedAction::new(action, countdown);
        *engine.inner.armed.lock().await = Some(Armed {
            canceller: armed.canceller(),
            action,
            ends_at: std::time::Instant::now() + countdown,
        });
        armed
    }

    #[tokio::test]
    async fn an_armed_shutdown_is_something_the_window_can_see() {
        // The whole bug. The engine armed these, counted them down, and
        // announced it with `eprintln!` -- which for a windowed app is
        // nowhere. Nothing reached the window, so nothing could be stopped.
        let (_dir, engine) = engine_with_queues();
        let _armed = arm(&engine, PostAction::Shutdown, std::time::Duration::from_secs(60)).await;

        let Response::Armed { armed } = engine.handle(&desktop(), Request::ArmedAction).await
        else {
            panic!("the engine should say what it is about to do");
        };
        let view = armed.expect("something is armed");
        assert_eq!(view.action, PostAction::Shutdown.describe());
        assert!(view.seconds_left > 0 && view.seconds_left <= 60, "{view:?}");
    }

    #[tokio::test]
    async fn nothing_armed_is_reported_as_nothing_rather_than_refused() {
        // The ordinary case, asked for on every tick. A rejection here would
        // put an error in the window's log twice a second forever.
        let (_dir, engine) = engine_with_queues();
        let Response::Armed { armed } = engine.handle(&desktop(), Request::ArmedAction).await
        else {
            panic!("expected an answer");
        };
        assert!(armed.is_none());
    }

    #[tokio::test]
    async fn cancelling_really_disarms_rather_than_only_hiding_it() {
        // A banner that goes away while the countdown carries on would be
        // worse than no banner at all, so this checks the action itself.
        let (_dir, engine) = engine_with_queues();
        let armed = arm(&engine, PostAction::Shutdown, std::time::Duration::from_secs(60)).await;

        engine.handle(&desktop(), Request::CancelPostAction).await;
        assert!(armed.is_cancelled(), "the action itself must be cancelled");

        let Response::Armed { armed: after } =
            engine.handle(&desktop(), Request::ArmedAction).await
        else {
            panic!("expected an answer");
        };
        assert!(after.is_none(), "and the window must stop showing it");
    }

    #[tokio::test]
    async fn a_countdown_that_has_run_out_stops_being_reported() {
        // Otherwise the banner outlives the thing it warns about, offering a
        // button to stop something that already happened.
        let (_dir, engine) = engine_with_queues();
        let _armed = arm(&engine, PostAction::Sleep, std::time::Duration::from_millis(1)).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        let Response::Armed { armed } = engine.handle(&desktop(), Request::ArmedAction).await
        else {
            panic!("expected an answer");
        };
        assert!(armed.is_none());
    }

    #[tokio::test]
    async fn the_network_may_not_ask_what_the_machine_is_about_to_do() {
        // It says this machine is about to be left unattended.
        assert!(Request::ArmedAction.local_only().is_some());
        let (_dir, engine) = engine_with_queues();
        let _armed = arm(&engine, PostAction::Shutdown, std::time::Duration::from_secs(60)).await;
        let reply = engine.handle(&ClientInfo::remote(), Request::ArmedAction).await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
    }

    fn engine_with_queues() -> (tempfile::TempDir, Arc<Engine>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), store);
        (dir, engine)
    }

    /// Makes a queue through the same path the window uses.
    async fn make_queue(engine: &Arc<Engine>, name: &str, at_once: u32) -> i64 {
        let response = engine
            .handle(&desktop(), Request::SetQueue { name: name.into(), max_concurrent: at_once })
            .await;
        let Response::Queues { queues } = response else {
            panic!("expected the queues back, got {response:?}");
        };
        queues.iter().find(|queue| queue.name == name).expect("the new queue").id
    }

    async fn queued_request(url: &str, queue: i64) -> DownloadRequest {
        DownloadRequest { queue: Some(queue), ..request(url) }
    }

    #[tokio::test]
    async fn a_queue_holds_its_downloads_to_its_own_limit() {
        let (_dir, engine) = engine_with_queues();
        // Room for far more than the queue allows, so it is the queue doing
        // the holding back and not the global limit.
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 2).await;

        for n in 0..5 {
            let request = queued_request(&silent(&format!("big-{n}.bin")), overnight).await;
            engine.enqueue(&desktop(), request).await;
        }

        assert_eq!(engine.outstanding().await, 2, "the queue allows two");
        assert_eq!(engine.waiting().await, 3);
    }

    #[tokio::test]
    async fn a_full_queue_does_not_hold_up_an_unqueued_download() {
        // The head-of-line case, end to end: the queued jobs are older, so
        // a scheduler that took simply the oldest waiting job would never
        // reach the unqueued one and the app would look frozen.
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 1).await;

        for n in 0..3 {
            let request = queued_request(&silent(&format!("q-{n}.bin")), overnight).await;
            engine.enqueue(&desktop(), request).await;
        }
        engine.enqueue(&desktop(), request(&silent("free.bin"))).await;

        assert_eq!(engine.outstanding().await, 2, "one from the queue, plus the unqueued one");
    }

    #[tokio::test]
    async fn switching_a_queue_off_starts_nothing_more() {
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 4).await;
        engine.handle(&desktop(), Request::EnableQueue { id: overnight, enabled: false }).await;

        for n in 0..3 {
            let request = queued_request(&silent(&format!("q-{n}.bin")), overnight).await;
            engine.enqueue(&desktop(), request).await;
        }

        assert_eq!(engine.outstanding().await, 0, "a switched-off queue starts nothing");
        assert_eq!(engine.waiting().await, 3);

        engine.handle(&desktop(), Request::EnableQueue { id: overnight, enabled: true }).await;
        assert_eq!(engine.outstanding().await, 3, "switching it on releases them");
    }

    #[tokio::test]
    async fn raising_a_queue_limit_releases_what_was_waiting() {
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 1).await;
        for n in 0..3 {
            let request = queued_request(&silent(&format!("q-{n}.bin")), overnight).await;
            engine.enqueue(&desktop(), request).await;
        }
        assert_eq!(engine.outstanding().await, 1);

        // Nothing finished here. Without a pump on the change, these would
        // sit waiting until some unrelated download happened to end.
        make_queue(&engine, "overnight", 3).await;
        assert_eq!(engine.outstanding().await, 3);
    }

    #[tokio::test]
    async fn a_queue_limit_reaches_the_downloads_already_in_it() {
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 2).await;
        let request = queued_request(&silent("slow.bin"), overnight).await;
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("the download was not taken");
        };

        let reply = engine
            .handle(&desktop(), Request::SetQueueLimit { id: overnight, bytes_per_sec: 1 << 20 })
            .await;
        let Response::Queues { queues } = reply else { panic!("expected the queue list back") };
        let listed = queues.iter().find(|queue| queue.id == overnight).expect("the queue");
        assert_eq!(listed.speed_limit, 1 << 20, "the window is told what it set");

        // The limiter the running download holds, reached through its own:
        // retuned in place, so a download that started before the limit was
        // set is under it now rather than at its next start.
        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("the job");
        let limiter = job.config.fetch.limiter.as_ref().expect("a limiter");
        assert_eq!(limiter.rate(), 0, "the download itself was given no cap");
        assert_eq!(
            engine.inner.queue_limiters.lock().await.get(&overnight).map(|limit| limit.rate()),
            Some(1 << 20),
            "the queue's own limiter is the one carrying it"
        );
    }

    #[tokio::test]
    async fn a_limit_on_a_queue_that_is_not_there_is_refused() {
        let (_dir, engine) = engine_with_queues();
        let reply = engine
            .handle(&desktop(), Request::SetQueueLimit { id: 404, bytes_per_sec: 1 << 20 })
            .await;
        assert!(
            matches!(reply, Response::Rejected { .. }),
            "a limit written against nothing would be lost without a word"
        );
    }

    #[tokio::test]
    async fn a_queue_limit_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());

        let first = engine_with_store(dir.path(), Arc::clone(&store));
        let overnight = make_queue(&first, "overnight", 2).await;
        first
            .handle(&desktop(), Request::SetQueueLimit { id: overnight, bytes_per_sec: 2 << 20 })
            .await;

        // A second engine over the same rows, as a restart would be. The
        // limit belongs to the queue, so it has to be there before anything
        // is put in it -- not recovered from a download that happens to
        // remember what it was running under.
        let second = engine_with_store(dir.path(), store);
        assert_eq!(
            second.inner.queue_limiters.lock().await.get(&overnight).map(|limit| limit.rate()),
            Some(2 << 20),
            "the queue came back without its limit"
        );
    }

    #[tokio::test]
    async fn taking_a_download_out_of_a_queue_lets_it_start() {
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 1).await;

        let first = queued_request(&silent("a.bin"), overnight).await;
        engine.enqueue(&desktop(), first).await;
        let second = queued_request(&silent("b.bin"), overnight).await;
        let Response::Accepted { id } = engine.enqueue(&desktop(), second).await else {
            panic!("the second should be accepted");
        };
        assert_eq!(engine.waiting().await, 1);

        let own = || async {
            let jobs = engine.inner.jobs.lock().await;
            jobs.get(&id).unwrap().config.fetch.limiter.clone().expect("a limiter")
        };
        engine
            .handle(&desktop(), Request::SetQueueLimit { id: overnight, bytes_per_sec: 1 << 20 })
            .await;
        assert_eq!(own().await.tightest(), 1 << 20);
        engine.handle(&desktop(), Request::AssignQueue { id, queue: None }).await;
        assert_eq!(own().await.tightest(), 0, "and its speed goes with it");
        assert_eq!(engine.waiting().await, 0, "out of the queue, the global limit governs it");
    }

    #[tokio::test]
    async fn removing_a_queue_keeps_its_downloads_and_releases_them() {
        let (_dir, engine) = engine_with_queues();
        set_limit(&engine, 8).await;
        let overnight = make_queue(&engine, "overnight", 1).await;
        for n in 0..3 {
            let request = queued_request(&silent(&format!("q-{n}.bin")), overnight).await;
            engine.enqueue(&desktop(), request).await;
        }

        engine.handle(&desktop(), Request::RemoveQueue { id: overnight }).await;

        let Response::Status { jobs } = engine.status(None).await else { panic!("status") };
        assert_eq!(jobs.len(), 3, "tidying a queue away must not take its downloads with it");
        assert!(jobs.iter().all(|job| job.queue.is_none()), "they should be unqueued");
        assert_eq!(engine.outstanding().await, 3, "and free to start");
    }

    #[tokio::test]
    async fn a_download_says_which_queue_it_is_in() {
        let (_dir, engine) = engine_with_queues();
        let overnight = make_queue(&engine, "overnight", 2).await;
        let request = queued_request("http://127.0.0.1:9/a.bin", overnight).await;
        engine.enqueue(&desktop(), request).await;

        let Response::Status { jobs } = engine.status(None).await else { panic!("status") };
        assert_eq!(jobs[0].queue, Some(overnight));
        assert_eq!(
            jobs[0].queue_name.as_deref(),
            Some("overnight"),
            "the name is filled in on the way out, not stored on the job"
        );
    }

    #[tokio::test]
    async fn a_queue_that_does_not_exist_is_refused_rather_than_ignored() {
        // Ignoring it would start the download at once, which is the
        // opposite of what naming a queue asked for.
        let (_dir, engine) = engine_with_queues();
        let request = queued_request("http://127.0.0.1:9/a.bin", 404).await;
        assert!(matches!(engine.enqueue(&desktop(), request).await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn a_nameless_queue_and_an_oversized_one_are_refused() {
        let (_dir, engine) = engine_with_queues();
        for bad in [
            Request::SetQueue { name: "   ".into(), max_concurrent: 2 },
            Request::SetQueue { name: "ok".into(), max_concurrent: 0 },
            Request::SetQueue {
                name: "ok".into(),
                max_concurrent: crate::queues::MOST_AT_ONCE + 1,
            },
        ] {
            assert!(
                matches!(engine.handle(&desktop(), bad).await, Response::Rejected { .. }),
                "should be refused"
            );
        }
    }

    #[tokio::test]
    async fn a_browser_cannot_manage_queues() {
        let (_dir, engine) = engine_with_queues();
        let browser = browser();
        pair(&engine, &browser).await;

        for request in [
            Request::ListQueues,
            Request::SetQueue { name: "theirs".into(), max_concurrent: 4 },
            Request::EnableQueue { id: 1, enabled: false },
            Request::RemoveQueue { id: 1 },
            Request::AssignQueue { id: JobId(1), queue: Some(1) },
            Request::SetQueueLimit { id: 1, bytes_per_sec: 1 << 20 },
        ] {
            assert!(
                matches!(engine.handle(&browser, request).await, Response::Rejected { .. }),
                "a browser must not decide what runs and when"
            );
        }
    }

    /// Every day of the week, which makes a rule apply whenever the test
    /// happens to run. A rule tied to a weekday would pass or fail by the
    /// day somebody checked out the repository.
    const EVERY_DAY: u8 = 0b0111_1111;

    /// A window covering right now, however wide it needs to be.
    ///
    /// Midnight to midnight: the clock inside the engine is the machine's
    /// own, and no paused tokio clock moves it, so the only rule guaranteed
    /// to be in force is one that covers the whole day.
    fn all_day(bytes_per_sec: u64, stop: bool) -> Request {
        Request::SetBandwidthRule {
            id: None,
            days: EVERY_DAY,
            start_minute: 0,
            end_minute: crate::schedule::END_OF_DAY,
            bytes_per_sec,
            stop,
        }
    }

    #[tokio::test]
    async fn a_rule_in_force_reaches_the_live_limiter() {
        // The join that matters: the rules are proved on their own in
        // `schedule`, but a rule that never reaches the limiter would slow
        // nothing down and every one of those tests would still pass.
        let (_dir, engine) = engine_with_queues();
        engine.inner.limiter.set_rate(0);

        let reply = engine.handle(&desktop(), all_day(500_000, false)).await;
        assert!(matches!(reply, Response::BandwidthRules { .. }), "{reply:?}");

        assert_eq!(
            engine.inner.limiter.rate(),
            500_000,
            "the rule should have taken effect without waiting for a boundary",
        );
    }

    #[tokio::test]
    async fn adding_a_rule_wakes_the_schedule() {
        // It was asleep for ten minutes on having no rules at all, so a stop
        // written for two minutes from now was ignored until it woke.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), store);
        // Let the engine's own task go to sleep first, then wait as it does.
        let waited = {
            let inner = Arc::clone(&engine.inner);
            tokio::spawn(async move {
                let read_at = crate::schedule::now_to_the_second();
                until_the_next_look(&inner, read_at).await;
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waited.is_finished());

        // Twice, because the engine's own task takes one of them.
        for start in [60, 120] {
            engine.set_bandwidth_rule(None, 1, start, start + 1, 1, false).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let woken = tokio::time::timeout(std::time::Duration::from_secs(5), waited).await;
        assert!(woken.is_ok(), "it slept through the change");
    }

    #[tokio::test]
    async fn a_rule_wins_over_the_everyday_limit_in_both_directions() {
        // The decision the user made: inside a window the rule is the
        // answer, which is what makes "slow normally, full speed
        // overnight" expressible. Taking the lower of the two would make
        // the second half of this impossible.
        let (_dir, engine) = engine_with_queues();

        let settings = Settings { speed_limit_bytes_per_sec: 1_000_000, ..Settings::default() };
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
        assert_eq!(engine.inner.limiter.rate(), 1_000_000, "no rules yet");

        // Tighter than the setting.
        let slow = engine.handle(&desktop(), all_day(100_000, false)).await;
        let Response::BandwidthRules { rules, .. } = slow else { panic!("expected the rules") };
        assert_eq!(engine.inner.limiter.rate(), 100_000);

        // And looser, which is the half a minimum would forbid. The same
        // rule changed rather than a second one added: two rules covering
        // the same window would both be in force, and the tighter would
        // rightly win -- which would be testing the overlap rule, not this.
        let open = engine
            .handle(
                &desktop(),
                Request::SetBandwidthRule {
                    id: Some(rules[0].id),
                    days: EVERY_DAY,
                    start_minute: 0,
                    end_minute: crate::schedule::END_OF_DAY,
                    bytes_per_sec: 0,
                    stop: false,
                },
            )
            .await;
        assert_eq!(engine.inner.limiter.rate(), 0, "a rule may lift the limit too: {open:?}");
    }

    #[tokio::test]
    async fn saving_unrelated_settings_does_not_wipe_out_a_rule() {
        // The hazard this commit fixes. `set_rate` used to fire only when
        // the number in the settings had changed, so a save that changed
        // something else left the schedule un-asserted, and one that
        // changed the number wrote straight over a window.
        let (_dir, engine) = engine_with_queues();
        engine.handle(&desktop(), all_day(250_000, false)).await;
        assert_eq!(engine.inner.limiter.rate(), 250_000);

        // Nothing to do with the speed limit.
        let settings = Settings { sort_into_folders: false, ..Settings::default() };
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
        assert_eq!(engine.inner.limiter.rate(), 250_000, "the rule still decides");

        // And one that does change it.
        let settings = Settings { speed_limit_bytes_per_sec: 9_000_000, ..Settings::default() };
        engine.handle(&desktop(), Request::SetSettings(settings)).await;
        assert_eq!(
            engine.inner.limiter.rate(),
            250_000,
            "a rule in force is not overwritten by the everyday limit",
        );
    }

    #[tokio::test]
    async fn removing_the_last_rule_hands_the_limit_back_to_the_settings() {
        let (_dir, engine) = engine_with_queues();
        let settings = Settings { speed_limit_bytes_per_sec: 2_000_000, ..Settings::default() };
        engine.handle(&desktop(), Request::SetSettings(settings)).await;

        let reply = engine.handle(&desktop(), all_day(50_000, false)).await;
        let Response::BandwidthRules { rules, .. } = reply else { panic!("{reply:?}") };
        assert_eq!(engine.inner.limiter.rate(), 50_000);

        engine.handle(&desktop(), Request::RemoveBandwidthRule { id: rules[0].id }).await;
        assert_eq!(
            engine.inner.limiter.rate(),
            2_000_000,
            "with no rule left, the everyday limit applies again",
        );
    }

    async fn until(mut wanted: impl AsyncFnMut() -> bool) -> bool {
        for _ in 0..100 {
            if wanted().await {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_data_allowance_that_is_used_up_holds_downloads_until_there_is_more() {
        let (_dir, engine) = engine_with_queues();
        let allow = |bytes| Settings { data_allowance_bytes: bytes, ..Settings::default() };
        engine.set_settings(allow(1000)).await;
        engine.inner.limiter.note(999);
        assert!(until(async || engine.inner.allowance.lock().await.used == 999).await);
        assert_eq!(*engine.inner.in_force.lock().await, crate::schedule::Action::Limit(0));

        engine.inner.limiter.note(1);
        let stopped = async || *engine.inner.in_force.lock().await == crate::schedule::Action::Stop;
        assert!(until(stopped).await, "it was used up and downloads went on");
        let reply = engine.handle(&desktop(), Request::DataAllowance).await;
        let Response::DataAllowance { allowance: Some(view) } = reply else { panic!("{reply:?}") };
        assert!(view.spent && view.used == 1000 && view.limit == 1000, "{view:?}");
        assert!(view.renews_in.is_some_and(|left| (1439..=1440).contains(&left)), "{view:?}");

        let request = DownloadRequest {
            url: "https://example.invalid/held.bin".into(),
            ..Default::default()
        };
        let queued = engine.handle(&desktop(), Request::Enqueue(request)).await;
        let Response::Accepted { id } = queued else { panic!("{queued:?}") };
        assert!(engine.inner.jobs.lock().await[&id].waiting);

        engine.set_settings(allow(5000)).await;
        let started = async || !engine.inner.jobs.lock().await[&id].waiting;
        assert!(until(started).await, "it was given more and nothing went on");
    }

    #[tokio::test]
    async fn an_allowance_used_up_before_a_restart_still_is() {
        let dir = tempfile::tempdir().unwrap();
        let used = crate::allowance::Allowance { began: unix_now(), used: 2000 };
        used.save(&dir.path().join("allowance.json"));
        let settings = Settings { data_allowance_bytes: 1000, ..Settings::default() };
        save_settings(&dir.path().join("settings.json"), &settings);

        let engine =
            Engine::with_settings_file(dir.path().into(), 8, dir.path().join("settings.json"));
        let stopped = async || *engine.inner.in_force.lock().await == crate::schedule::Action::Stop;
        assert!(until(stopped).await);
    }

    #[tokio::test]
    async fn a_list_can_be_followed_once_and_only_by_the_person_here() {
        let (_dir, engine) = engine_with_queues();
        let follow = |url: &str| Request::Follow { url: url.to_owned(), words: String::new() };
        let list = "https://www.youtube.com/playlist?list=PLx";
        for other in [browser(), remote()] {
            let reply = engine.handle(&other, follow(list)).await;
            assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
        }
        for wrong in ["https://www.youtube.com/watch?v=a", "file:///c:/x", "nonsense"] {
            let reply = engine.handle(&desktop(), follow(wrong)).await;
            assert!(matches!(reply, Response::Rejected { .. }), "{wrong}: {reply:?}");
        }
        let reply = engine.handle(&desktop(), follow(list)).await;
        let Response::Follows { follows } = reply else { panic!("{reply:?}") };
        assert_eq!(follows.len(), 1);
        let reply = engine.handle(&desktop(), follow(list)).await;
        assert!(matches!(reply, Response::Rejected { .. }), "{reply:?}");
        let reply = engine.handle(&desktop(), Request::Unfollow { id: follows[0].id }).await;
        assert!(matches!(&reply, Response::Follows { follows } if follows.is_empty()), "{reply:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_feed_is_shown_and_followed_like_a_playlist() {
        let (_dir, engine) = engine_with_queues();
        let body = r#"<rss><channel><title>Pod</title>
            <item><title>One</title><enclosure url="https://a.invalid/default.mp3"/></item>
            <item><title>Words</title><link>https://a.invalid/words</link></item></channel></rss>"#;
        let answer = |kind: &str, body: &str| {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nConnection: close\r\n");
            let whole = format!("{head}Content-Length: {}\r\n\r\n{body}", body.len());
            &*Box::leak(whole.into_boxed_str())
        };
        let feed = format!("{}/feed", always(answer("application/rss+xml", body)).await);
        let grab = Request::GrabLinks { url: feed.clone(), follow: idm_ipc::GrabDepth::ThisPage };
        let Response::Grabbed { links, feed: true, note, .. } =
            engine.handle(&desktop(), grab).await
        else {
            panic!("a feed should be read")
        };
        assert_eq!(links[0].name.as_deref(), Some("One.mp3"));
        assert_eq!((links.len(), note.as_deref()), (1, Some("1 more has nothing to download")));

        let follow = |url: &str| Request::Follow { url: url.to_owned(), words: " one ".into() };
        let Response::Follows { follows } = engine.handle(&desktop(), follow(&feed)).await else {
            panic!("and followed")
        };
        assert!(follows[0].feed && follows[0].words == "one", "{follows:?}");
        let page = always(answer("text/html", "<html>a page</html>")).await;
        let reply = engine.handle(&desktop(), follow(&page)).await;
        assert!(
            matches!(&reply, Response::Rejected { reason } if reason.contains("not a feed")),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn a_stop_window_holds_downloads_back_and_says_so() {
        let (_dir, engine) = engine_with_queues();
        let reply = engine.handle(&desktop(), all_day(0, true)).await;

        let Response::BandwidthRules { now, .. } = reply else { panic!("{reply:?}") };
        assert!(now.stopped, "the window should be in force: {now:?}");
        assert!(now.from_a_rule);

        // And nothing starts while it is.
        let request = DownloadRequest {
            url: "https://example.invalid/held.bin".into(),
            ..Default::default()
        };
        let queued = engine.handle(&desktop(), Request::Enqueue(request)).await;
        let Response::Accepted { id } = queued else { panic!("{queued:?}") };

        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("the job should be registered");
        assert!(job.waiting, "it should be waiting rather than running: {:?}", job.status.state);
    }

    #[tokio::test]
    async fn the_schedule_says_what_it_is_doing_without_the_window_working_it_out() {
        // So the window does not need a second copy of the overlap rules
        // in JavaScript, free to disagree with the one that decides.
        let (_dir, engine) = engine_with_queues();
        let settings = Settings { speed_limit_bytes_per_sec: 7_000, ..Settings::default() };
        engine.handle(&desktop(), Request::SetSettings(settings)).await;

        let reply = engine.handle(&desktop(), Request::ListBandwidthRules).await;
        let Response::BandwidthRules { rules, now } = reply else { panic!("{reply:?}") };
        assert!(rules.is_empty());
        assert!(!now.from_a_rule, "nothing is scheduled");
        assert_eq!(now.bytes_per_sec, 7_000, "so the everyday limit is what is in force");
        assert_eq!(now.changes_in, None, "and nothing is going to change it");
    }

    #[tokio::test]
    async fn a_rule_that_could_never_apply_is_refused_in_words() {
        let (_dir, engine) = engine_with_queues();
        let request = Request::SetBandwidthRule {
            id: None,
            days: 0,
            start_minute: 9 * 60,
            end_minute: 17 * 60,
            bytes_per_sec: 0,
            stop: false,
        };
        match engine.handle(&desktop(), request).await {
            Response::Rejected { reason } => assert!(reason.contains("day"), "{reason}"),
            other => panic!("a rule with no days should be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_browser_cannot_change_when_downloads_run() {
        // A schedule decides what runs and when, exactly as a queue does.
        let (_dir, engine) = engine_with_queues();
        let browser = browser();
        pair(&engine, &browser).await;

        for request in
            [Request::ListBandwidthRules, all_day(0, true), Request::RemoveBandwidthRule { id: 1 }]
        {
            match engine.handle(&browser, request).await {
                Response::Rejected { reason } => {
                    assert!(reason.contains("schedule"), "say what was refused: {reason}");
                }
                other => panic!("a browser must not touch the schedule, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_browser_cannot_see_or_change_saved_passwords() {
        // Listing is refused as firmly as writing. The list alone says
        // which sites this person has an account with, which is not
        // something a web page gets to learn even with no password on it.
        let (_dir, engine) = engine_with_queues();
        let browser = browser();
        pair(&engine, &browser).await;

        let scope = idm_ipc::CredentialScope::Site { url: "https://example.com".into() };
        for request in [
            Request::ListCredentials,
            Request::SetCredential {
                scope: scope.clone(),
                username: "me".into(),
                password: idm_ipc::SecretString::new("hunter2"),
            },
            Request::RemoveCredential { scope: scope.clone() },
        ] {
            match engine.handle(&browser, request).await {
                Response::Rejected { reason } => {
                    assert!(reason.contains("saved passwords"), "say what was refused: {reason}");
                }
                other => panic!("a browser must not touch saved passwords, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn the_app_may_ask_what_is_saved() {
        // Read-only, and only under this app's own prefix, so running it
        // cannot disturb anything in the machine's real vault.
        let (_dir, engine) = engine_with_queues();
        match engine.handle(&desktop(), Request::ListCredentials).await {
            Response::Credentials { entries } => {
                // Whatever is there, none of it carries a password: the
                // type has no field for one.
                let shown = format!("{entries:?}");
                assert!(!shown.contains("password"), "{shown}");
            }
            other => panic!("the app should get the list, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_password_for_something_that_cannot_ask_for_one_is_refused() {
        // Refused at the engine rather than stored against a scheme no
        // download will ever look up, which would show in the list as a
        // password that is set up and never work.
        let (_dir, engine) = engine_with_queues();
        let request = Request::SetCredential {
            scope: idm_ipc::CredentialScope::Site { url: "ftp://example.com".into() },
            username: "me".into(),
            password: idm_ipc::SecretString::new("hunter2"),
        };
        match engine.handle(&desktop(), request).await {
            Response::Rejected { reason } => assert!(reason.contains("http"), "{reason}"),
            other => panic!("that scheme should be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_browser_cannot_install_a_program() {
        // The sharpest edge in the whole surface: `FetchSidecar` has the
        // engine download an executable and then run it. The name picks an
        // entry out of a compiled-in manifest rather than carrying an
        // address, so even an allowed caller cannot choose what is
        // fetched -- and a web page is not an allowed caller at all.
        let (_dir, engine) = engine_with_queues();
        let browser = browser();
        pair(&engine, &browser).await;

        for request in [Request::ListSidecars, Request::FetchSidecar { name: "ffmpeg".into() }] {
            match engine.handle(&browser, request).await {
                Response::Rejected { reason } => {
                    assert!(reason.contains("install"), "say what was refused: {reason}");
                }
                other => panic!("a browser must not install programs, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn the_app_is_told_what_it_can_fetch_without_fetching_anything() {
        let (_dir, engine) = engine_with_queues();
        match engine.handle(&desktop(), Request::ListSidecars).await {
            Response::Sidecars { tools } => {
                assert!(tools.iter().any(|tool| tool.name == "ffmpeg"), "{tools:?}");
                for tool in tools {
                    // The size is what the question is asked with, so a
                    // zero would make the asking dishonest.
                    assert!(tool.bytes > 0, "{} states no size", tool.name);
                    assert!(!tool.why.is_empty(), "{} does not say what it is for", tool.name);
                }
            }
            other => panic!("the app should get the list, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_app_cannot_fetch_something_that_is_not_in_the_manifest() {
        // The name is an index into a fixed list, not an instruction. A
        // client that invents one gets a refusal rather than a download.
        let (_dir, engine) = engine_with_queues();
        match engine.handle(&desktop(), Request::FetchSidecar { name: "curl".into() }).await {
            Response::Rejected { reason } => assert!(reason.contains("no sidecar"), "{reason}"),
            other => panic!("an unknown name should be refused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_browser_cannot_name_a_queue_on_a_download() {
        let request = DownloadRequest {
            url: "https://example.invalid/a.bin".into(),
            queue: Some(1),
            ..Default::default()
        };
        assert!(request.validate().is_err(), "refused for a browser");
        assert!(request.validate_with(true).is_ok(), "allowed for the app");
    }

    #[tokio::test]
    async fn queues_without_a_database_are_refused_rather_than_forgotten() {
        // The engine runs without the store on purpose, but a queue that did
        // not survive a restart would be a worse lie than a refusal.
        let (_dir, engine) = engine();
        let response = engine
            .handle(&desktop(), Request::SetQueue { name: "x".into(), max_concurrent: 2 })
            .await;
        let Response::Rejected { reason } = response else { panic!("expected a refusal") };
        assert!(reason.contains("database"), "{reason}");
    }

    #[tokio::test]
    async fn a_queue_survives_a_restart_with_its_downloads_still_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());

        let first = engine_with_store(dir.path(), Arc::clone(&store));
        set_limit(&first, 8).await;
        let overnight = make_queue(&first, "overnight", 1).await;
        for n in 0..2 {
            let request = queued_request(&format!("http://127.0.0.1:9/q-{n}.bin"), overnight).await;
            first.enqueue(&desktop(), request).await;
        }

        // A second engine over the same rows, as a restart would be.
        let second = engine_with_store(dir.path(), store);
        set_limit(&second, 8).await;
        set_resume_on_start(&second, true).await;
        second.restore_interrupted().await;

        let Response::Queues { queues } = second.handle(&desktop(), Request::ListQueues).await
        else {
            panic!("expected the queues");
        };
        assert_eq!(queues.len(), 1, "the queue should still be there");
        assert_eq!(queues[0].max_concurrent, 1);
        assert_eq!(
            queues[0].running + queues[0].waiting,
            2,
            "both downloads should come back in it"
        );
        assert_eq!(second.outstanding().await, 1, "and still be held to its limit");
    }

    #[tokio::test]
    async fn no_more_than_the_limit_start_at_once() {
        // The guard is against a burst: `start` only spawns, and the job's
        // state changes a moment later, so a pump that counted running jobs
        // would see nothing running on each of five rapid enqueues and start
        // all five.
        let (_dir, engine) = engine();
        set_limit(&engine, 2).await;

        // A distinct address each: asking for the same one twice now
        // continues the first rather than starting a second, which is right
        // for a user and wrong for counting slots.
        for n in 0..5 {
            engine.enqueue(&desktop(), request(&silent(&format!("big-{n}.bin")))).await;
        }

        assert_eq!(engine.outstanding().await, 2, "only two may hold a slot");
        assert_eq!(engine.waiting().await, 3, "the rest wait their turn");
    }

    #[tokio::test]
    async fn a_waiting_download_starts_when_a_slot_frees() {
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;

        for n in 0..3 {
            engine.enqueue(&desktop(), request(&format!("http://127.0.0.1:9/big-{n}.bin"))).await;
        }
        assert_eq!(engine.outstanding().await, 1);
        assert_eq!(engine.waiting().await, 2);

        // The first one fails -- nothing is listening on port 9 -- which is
        // a finish like any other and must free its slot.
        let started = std::time::Instant::now();
        while engine.waiting().await > 0 && started.elapsed() < std::time::Duration::from_secs(20) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        assert_eq!(engine.waiting().await, 0, "every job should have had its turn");
    }

    #[tokio::test]
    async fn a_limit_of_zero_still_runs_one() {
        // A queue that runs nothing is a stall with no way out of it from
        // the UI, so the floor is one rather than an honoured zero.
        let (_dir, engine) = engine();
        set_limit(&engine, 0).await;

        engine.enqueue(&desktop(), request(&silent("big.bin"))).await;
        assert_eq!(engine.outstanding().await, 1);
    }

    #[tokio::test]
    async fn queued_downloads_are_visible_while_they_wait() {
        // A download that is going to happen later should say so, rather
        // than vanish until its turn comes.
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;
        for n in 0..3 {
            engine.enqueue(&desktop(), request(&silent(&format!("big-{n}.bin")))).await;
        }

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a status listing");
        };
        assert_eq!(jobs.len(), 3, "all three should be listed");
        assert!(
            jobs.iter().any(|job| job.state == JobState::Queued),
            "the waiting ones should read as queued"
        );
    }

    #[tokio::test]
    async fn an_interrupted_download_comes_back_after_a_restart() {
        // What a reboot looks like from the engine's side: rows left behind
        // by a process that is gone, and a new one that has to find them.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());

        let row = store
            .add_job(&idm_store::NewJob {
                url: "http://127.0.0.1:9/big.bin".into(),
                filename: "big.bin".into(),
                output_dir: dir.path().join("downloads").display().to_string(),
                total: Some(1 << 30),
                ..Default::default()
            })
            .unwrap();
        store.update_progress(row, 512 << 20, None).unwrap();
        store.set_job_state(row, idm_store::JobState::Running, None).unwrap();

        // The engine stops. Nothing is working on that row any more.
        store.requeue_interrupted().unwrap();

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        set_limit(&engine, 1).await;
        // Restored, but not started, so the assertion is about what came
        // back rather than about a download racing it.
        set_resume_on_start(&engine, false).await;

        assert_eq!(engine.restore_interrupted().await.unfinished, 1);

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].filename, "big.bin");
        assert_eq!(jobs[0].state, JobState::Paused, "it should be waiting, not running");
        assert_eq!(jobs[0].downloaded, 512 << 20, "progress should come back with it");
    }

    /// Waits for a download to end one way or the other.
    async fn ended(engine: &Arc<Engine>, id: JobId) -> JobStatus {
        for _ in 0..400 {
            let Response::Status { jobs } = engine.status(Some(id)).await else { panic!() };
            if matches!(jobs[0].state, JobState::Failed | JobState::Completed) {
                // The row is written a moment after the list says so.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                return jobs[0].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("it never ended");
    }

    /// A server on this machine that answers everything with `reply`.
    async fn always(reply: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut asked = [0u8; 4096];
                    let _ = socket.read(&mut asked).await;
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        base
    }

    const GONE: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const HERE: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";

    async fn on_the_list(engine: &Arc<Engine>) -> Vec<JobStatus> {
        let Response::Status { jobs } = engine.status(None).await else { panic!() };
        jobs
    }

    #[tokio::test]
    async fn a_failed_download_is_still_on_the_list_after_a_restart() {
        // It used to be there until the app closed and gone when it opened,
        // taking the error and the New link button with it.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let first = engine_with_store(dir.path(), Arc::clone(&store));
        let base = always(GONE).await;
        let reply = first.enqueue(&desktop(), request(&format!("{base}/gone.bin"))).await;
        let Response::Accepted { id } = reply else { panic!("{reply:?}") };
        let before = ended(&first, id).await;
        assert_eq!(before.state, JobState::Failed);

        let second = engine_with_store(dir.path(), Arc::clone(&store));
        set_resume_on_start(&second, true).await;
        assert_eq!(second.restore_interrupted().await.unfinished, 0, "it was not interrupted");
        let after = on_the_list(&second).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, JobState::Failed, "nor is it started again unasked");
        assert_eq!(after[0].error, before.error);
        assert_eq!(after[0].error_kind.as_deref(), Some("http.not_found"));

        // And a working address finishes it, under the row it always had.
        let base = always(HERE).await;
        let fresh = format!("{base}/moved.bin");
        let reply = second.refresh_url(after[0].id, fresh.clone(), None, None).await;
        assert!(matches!(reply, Response::Accepted { .. }), "{reply:?}");
        assert_eq!(ended(&second, after[0].id).await.state, JobState::Completed);
        let rows = store.history(10).unwrap();
        assert_eq!(rows.len(), 1, "one download, one line in History");
        assert_eq!(rows[0].state, idm_store::JobState::Completed);
        assert_eq!(rows[0].url, fresh);
    }

    /// Fetches a five-byte file through `engine`, all the way to the disk.
    async fn fetched_once(engine: &Arc<Engine>, name: &str) -> String {
        let url = format!("{}/{name}", always(HERE).await);
        let wanted = DownloadRequest { url: url.clone(), ..Default::default() };
        let Response::Accepted { id } = engine.enqueue(&desktop(), wanted).await else { panic!() };
        assert_eq!(ended(engine, id).await.state, JobState::Completed);
        url
    }

    async fn only_job(engine: &Arc<Engine>, id: JobId) -> JobStatus {
        let Response::Status { mut jobs } = engine.status(Some(id)).await else { panic!() };
        jobs.pop().expect("the job should be there")
    }

    #[tokio::test]
    async fn a_file_that_is_here_already_waits_to_be_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        fetched_once(&engine, "a.zip").await;

        // A fresh link to it, from another place, with no size given. The
        // server is asked.
        let fresh = format!("{}/a.zip", always(HERE).await);
        let wanted = DownloadRequest { url: fresh, ..Default::default() };
        let Response::Accepted { id } = engine.enqueue(&desktop(), wanted.clone()).await else {
            panic!()
        };
        let asked = only_job(&engine, id).await;
        assert_eq!(asked.state, JobState::Paused);
        let have = asked.already.expect("it should say what is here");
        assert!(have.there && have.downloaded && have.path.ends_with("a.zip"), "{have:?}");
        assert_eq!(asked.total, Some(5));

        // Neither a pause nor being handed over a second time answers it.
        engine.pause(id).await;
        let twice = engine.enqueue(&desktop(), wanted).await;
        assert!(matches!(twice, Response::Accepted { id: same } if same == id), "{twice:?}");
        assert!(only_job(&engine, id).await.already.is_some());

        // And it is still being asked after a restart.
        let second = engine_with_store(dir.path(), Arc::clone(&store));
        set_resume_on_start(&second, true).await;
        second.restore_interrupted().await;
        let after = on_the_list(&second).await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, JobState::Paused);
        assert!(after[0].already.is_some());

        // Yes, then.
        second.resume(after[0].id).await;
        let done = ended(&second, after[0].id).await;
        assert_eq!(done.state, JobState::Completed);
        assert!(done.already.is_none());
        assert_eq!(done.filename, "a (1).zip", "beside the first, not over it");
    }

    #[tokio::test]
    async fn one_that_is_not_wanted_again_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let url = fetched_once(&engine, "a.zip").await;
        let wanted = DownloadRequest { url, ..Default::default() };
        let Response::Accepted { id } = engine.enqueue(&desktop(), wanted).await else { panic!() };
        let have = only_job(&engine, id).await.already.expect("it was just fetched");

        let reply = engine.handle(&desktop(), Request::Dismiss { id }).await;
        assert!(matches!(reply, Response::Accepted { .. }), "{reply:?}");
        assert_eq!(on_the_list(&engine).await.len(), 1, "only the finished one");
        assert_eq!(store.history(10).unwrap().len(), 1);
        assert!(engine.inner.claimed.lock().await.is_empty(), "its name is free again");
        assert!(Path::new(&have.path).exists(), "and the copy that was here still is");
    }

    #[tokio::test]
    async fn a_page_cannot_answer_for_the_person() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), store);
        // Never in the history: a browser fetched this one by itself.
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("big.iso"), vec![0u8; 2 << 20]).unwrap();
        pair(&engine, &browser()).await;
        let wanted = DownloadRequest {
            size_hint: Some(2 << 20),
            again: true,
            ..request("http://127.0.0.1:9/big.iso")
        };
        let Response::Accepted { id } = engine.enqueue(&browser(), wanted.clone()).await else {
            panic!()
        };
        let have = only_job(&engine, id).await.already.expect("it is right there");
        assert!(!have.downloaded);

        // The person can, and it is the same download that starts.
        let reply = engine.enqueue(&desktop(), wanted).await;
        assert!(matches!(reply, Response::Accepted { id: same } if same == id), "{reply:?}");
        assert!(only_job(&engine, id).await.already.is_none());
    }

    #[tokio::test]
    async fn a_new_version_and_a_script_are_not_held_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let url = fetched_once(&engine, "a.zip").await;
        let same = DownloadRequest { url, ..Default::default() };

        let reply = engine.enqueue(&ClientInfo::rpc(), same.clone()).await;
        let Response::Accepted { id } = reply else { panic!("{reply:?}") };
        assert!(only_job(&engine, id).await.already.is_none(), "nobody is there to be asked");
        ended(&engine, id).await;

        // What was fetched before was a shorter file, and is gone.
        for row in store.history(10).unwrap() {
            store.update_progress(row.id, 4, Some(4)).unwrap();
            std::fs::remove_file(Path::new(&row.output_dir).join(&row.filename)).unwrap();
        }
        let Response::Accepted { id } = engine.enqueue(&desktop(), same).await else { panic!() };
        assert!(only_job(&engine, id).await.already.is_none(), "the size says it has changed");
    }

    #[tokio::test]
    async fn a_dismissed_failure_does_not_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let base = always(GONE).await;
        let url = format!("{base}/gone.bin");
        let Response::Accepted { id } = engine.enqueue(&desktop(), request(&url)).await else {
            panic!()
        };
        ended(&engine, id).await;

        let reply = engine.handle(&desktop(), Request::Dismiss { id }).await;
        assert!(matches!(reply, Response::Accepted { .. }), "{reply:?}");
        assert!(on_the_list(&engine).await.is_empty());
        assert_eq!(store.history(10).unwrap()[0].state, idm_store::JobState::Failed);

        let restarted = engine_with_store(dir.path(), Arc::clone(&store));
        restarted.restore_interrupted().await;
        assert!(on_the_list(&restarted).await.is_empty(), "it was dealt with");

        // Asked for again, it is the same download and back in sight.
        let again = engine.enqueue(&desktop(), request(&url)).await;
        assert!(matches!(again, Response::Accepted { id: same } if same == id), "{again:?}");
        assert_eq!(on_the_list(&engine).await.len(), 1);
    }

    #[tokio::test]
    async fn history_starts_the_failed_download_that_is_on_the_list() {
        // Not a second one beside it, and not a refusal for being "already
        // going", which is what keeping the row would otherwise have meant.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let base = always(GONE).await;
        let reply = engine.enqueue(&desktop(), request(&format!("{base}/gone.bin"))).await;
        let Response::Accepted { id } = reply else { panic!("{reply:?}") };
        ended(&engine, id).await;

        let row = store.history(10).unwrap()[0].id;
        let reply = engine.resume_history(row, None).await;
        assert!(matches!(reply, Response::Accepted { id: same } if same == id), "{reply:?}");
        assert_eq!(on_the_list(&engine).await.len(), 1);
    }

    #[tokio::test]
    async fn a_download_that_needed_a_retry_is_still_written_down() {
        // The row was let go of when the first attempt ended, so one dropped
        // connection meant the ending was never recorded: finished on disk,
        // "incomplete" in History, and fetched again after a restart.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));

        // Taken and let go, so that nothing answers there -- until it does.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let request = request(&format!("http://{address}/late.bin"));
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else { panic!() };
        for _ in 0..400 {
            if on_the_list(&engine).await[0].state == JobState::Reconnecting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(on_the_list(&engine).await[0].state, JobState::Reconnecting);

        let base = always(HERE).await;
        engine.refresh_url(id, format!("{base}/late.bin"), None, None).await;
        assert_eq!(ended(&engine, id).await.state, JobState::Completed);
        assert_eq!(store.history(10).unwrap()[0].state, idm_store::JobState::Completed);
    }

    /// Six pieces of a film, the last three of which have to wait to be let go.
    async fn a_film(
        go: Arc<tokio::sync::Semaphore>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (seen, go) = (Arc::clone(&seen), Arc::clone(&go));
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let got = socket.read(&mut request).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..got]).into_owned();
                    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                    seen.lock().unwrap().push(path.clone());
                    let body = if path.contains(".m3u8") {
                        let pieces: String =
                            (0..6).map(|n| format!("#EXTINF:2,\n{n}.mp4\n")).collect();
                        format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{pieces}#EXT-X-ENDLIST\n")
                    } else {
                        let n = path[1..2].parse::<u8>().unwrap();
                        if n >= 3 {
                            go.acquire().await.unwrap().forget();
                        }
                        char::from(b'a' + n).to_string().repeat(1000)
                    };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(format!("{head}{body}").as_bytes()).await;
                });
            }
        });
        (base, asked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_only_the_browser_can_get_is_left_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let offer = |base: &str, size: Option<u64>| DownloadRequest {
            offered: true,
            filename: Some("report.pdf".into()),
            mime: Some("application/pdf".into()),
            size_hint: size,
            ..request(&format!("{base}/export"))
        };
        const PAGE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4\r\nConnection: close\r\n\r\nform";
        const NOT_SO: &str =
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        const OTHER: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 4\r\nConnection: close\r\n\r\n%PDF";
        for (reply, size) in [(PAGE, None), (NOT_SO, None), (OTHER, Some(5 << 20))] {
            let answer = engine.enqueue(&desktop(), offer(&always(reply).await, size)).await;
            let Response::Rejected { reason } = answer else { panic!("{reply}: {answer:?}") };
            assert!(reason.contains("left to the browser"), "{reason}");
            let Response::Status { jobs } = engine.status(None).await else { panic!() };
            assert!(jobs.is_empty(), "as if it had never been asked for");
            assert!(store.jobs_to_restore().unwrap().is_empty());
        }

        // The same thing, and a server that is only busy, are both taken.
        let answer = engine.enqueue(&desktop(), offer(&always(OTHER).await, None)).await;
        let Response::Accepted { id } = answer else { panic!("{answer:?}") };
        assert_eq!(ended(&engine, id).await.state, JobState::Completed);
        const BUSY: &str =
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let answer = engine.enqueue(&desktop(), offer(&always(BUSY).await, None)).await;
        assert!(matches!(answer, Response::Accepted { .. }), "{answer:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_nobody_gives_for_does_not_keep_the_others_waiting() {
        let (dir, engine) = engine();
        set_limit(&engine, 1).await;
        let (id, _) = a_running_torrent(&engine, dir.path()).await;
        let behind = one_job(&engine, &silent("behind.bin")).await;
        let waits = async || engine.inner.jobs.lock().await.get(&behind).unwrap().waiting;
        assert!(waits().await, "it has only just begun");

        let long_ago = std::time::Instant::now().checked_sub(LONELY_TORRENT * 2).unwrap();
        {
            let mut jobs = engine.inner.jobs.lock().await;
            let torrent = jobs.get_mut(&id).unwrap();
            torrent.last_progress = long_ago;
            torrent.stage = Stage::Supervised;
        }
        pump(Arc::clone(&engine.inner)).await;
        assert!(!waits().await, "there was room beside it");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_torrent_goes_on_after_its_file_is_gone_and_is_fetched_once() {
        let (dir, engine) = engine();
        let (id, _) = a_running_torrent(&engine, dir.path()).await;
        let session = engine.inner.torrents.lock().await.clone().unwrap();
        let hash = engine.inner.live_torrents.lock().await[&id].info_hash();
        let file = dir.path().join("two.torrent");
        let copy = dir.path().join("copy.torrent");
        std::fs::copy(&file, &copy).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(session.inspect_held(&hash).await.unwrap().file_count, 2);

        // The same one by another name: said to be here, and left alone.
        let copied = copy.to_str().unwrap();
        let mut second = request(copied);
        second.filename = None;
        let Response::Accepted { id: other } = engine.enqueue(&desktop(), second).await else {
            panic!()
        };
        let job = ended(&engine, other).await;
        assert_eq!(job.state, JobState::Failed);
        assert!(job.error.as_deref().unwrap().contains("already here"), "{:?}", job.error);
        assert!(engine.inner.live_torrents.lock().await.contains_key(&id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_to_a_torrent_is_asked_for_like_any_other_file() {
        let (dir, engine) = engine();
        *engine.inner.torrents.lock().await = Some(parked_session(dir.path()).await);
        const PAGE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlogin";
        let link = format!("{}/film.torrent", always(PAGE).await);
        let Response::Accepted { id } = engine.enqueue(&desktop(), request(&link)).await else {
            panic!()
        };
        let job = ended(&engine, id).await;
        assert_eq!(job.error.as_deref(), Some("That link did not lead to a torrent"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_that_was_stopped_goes_on_with_the_pieces_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let engine =
            engine_with_store(dir.path(), Arc::new(idm_store::Store::in_memory().unwrap()));
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (base, asked) = a_film(Arc::clone(&go)).await;
        let film = request(&format!("{base}/film.m3u8"));
        let Response::Accepted { id } = engine.enqueue(&desktop(), film.clone()).await else {
            panic!()
        };
        let folder = PathBuf::from(output_dir_of(&engine, id).await).join(".film.parts");
        let here = |n: usize| folder.join(format!("v{n:06}")).is_file();
        let until = async |what: &dyn Fn() -> bool| {
            for _ in 0..200 {
                if what() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            panic!("it never came to that");
        };
        until(&|| (0..3).all(here)).await;
        engine.pause(id).await;
        assert!((0..3).all(here), "kept while it is paused");

        asked.lock().unwrap().clear();
        go.add_permits(20);
        engine.resume(id).await;
        let job = ended(&engine, id).await;
        assert_eq!(job.state, JobState::Completed, "{:?}", job.error);
        let again = asked.lock().unwrap().clone();
        assert!(!again.iter().any(|path| ["/0.mp4", "/1.mp4", "/2.mp4"].contains(&path.as_str())));
        let film_at = PathBuf::from(&job.output_dir).join(&job.filename);
        let whole: String = ('a'..='f').map(|letter| letter.to_string().repeat(1000)).collect();
        assert_eq!(std::fs::read_to_string(film_at).unwrap(), whole);
        assert!(!folder.exists());

        // Thrown away with the download it was for.
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        let (base, _) = a_film(go).await;
        let other = request(&format!("{base}/other.m3u8"));
        let Response::Accepted { id } = engine.enqueue(&desktop(), other).await else { panic!() };
        let folder = PathBuf::from(output_dir_of(&engine, id).await).join(".other.parts");
        until(&|| folder.join("v000002").is_file()).await;
        engine.cancel(id).await;
        until(&|| !folder.exists()).await;
    }

    /// A server that turns the first `times` requests away, and then sends
    /// `hello` to whoever has what it wants in the request.
    async fn after_refusing(times: usize, refusal: &'static str, wants: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut asked = 0;
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let got = socket.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..got]).to_lowercase();
                asked += 1;
                let reply = if asked <= times || !request.contains(wants) { refusal } else { HERE };
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        base
    }

    const BUSY: &str = "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\n\
                        Content-Length: 0\r\nConnection: close\r\n\r\n";
    const FORBIDDEN: &str =
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn a_busy_server_is_asked_again_and_not_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let engine =
            engine_with_store(dir.path(), Arc::new(idm_store::Store::in_memory().unwrap()));
        let url = format!("{}/a.bin", after_refusing(1, BUSY, "get").await);
        let Response::Accepted { id } = engine.enqueue(&desktop(), request(&url)).await else {
            panic!()
        };
        let job = ended(&engine, id).await;
        assert_eq!(job.state, JobState::Completed, "{:?}", job.error);
    }

    #[tokio::test]
    async fn a_server_that_is_always_busy_is_given_up_on_in_the_end() {
        let (_dir, engine) = engine();
        let id = JobId(1);
        let mut job = gone_quiet("https://files.example.invalid/a.bin", ZERO);
        let busy = Failure::from(DownloadError::Busy { status: 503, retry_after: None });
        let away = Failure::stalled();
        job.attempts = BUSY_TRIES - 1;
        engine.inner.jobs.lock().await.insert(id, job);
        assert!(!has_waited_enough(&engine.inner, id, &busy).await);
        engine.inner.jobs.lock().await.get_mut(&id).unwrap().attempts = BUSY_TRIES;
        assert!(has_waited_enough(&engine.inner, id, &busy).await);
        assert!(!has_waited_enough(&engine.inner, id, &away).await, "a network does come back");

        let secs =
            |attempts, asked| busy_delay(attempts, std::time::Duration::from_secs(asked)).as_secs();
        assert_eq!([secs(1, 0), secs(2, 0), secs(3, 0), secs(40, 0)], [5, 10, 20, 300]);
        assert_eq!(secs(1, 90), 90, "it said when");
        assert_eq!(secs(1, 999_999), 3600, "but not for ever");
    }

    #[tokio::test]
    async fn starting_it_in_the_browser_again_brings_the_cookies() {
        let dir = tempfile::tempdir().unwrap();
        let engine =
            engine_with_store(dir.path(), Arc::new(idm_store::Store::in_memory().unwrap()));
        let url = format!("{}/a.bin", after_refusing(0, FORBIDDEN, "cookie: in=yes").await);
        let Response::Accepted { id } = engine.enqueue(&desktop(), request(&url)).await else {
            panic!()
        };
        assert_eq!(ended(&engine, id).await.state, JobState::Failed);

        let again = DownloadRequest { cookies: Some("in=yes".into()), ..request(&url) };
        let reply = engine.enqueue(&desktop(), again).await;
        assert!(matches!(reply, Response::Accepted { id: same } if same == id), "{reply:?}");
        assert_eq!(ended(&engine, id).await.state, JobState::Completed);
    }

    #[tokio::test]
    async fn a_download_says_which_browser_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let engine =
            engine_with_store(dir.path(), Arc::new(idm_store::Store::in_memory().unwrap()));
        let base = after_refusing(0, FORBIDDEN, "user-agent: somebrowser/1").await;
        let from_a_browser = DownloadRequest {
            user_agent: Some("SomeBrowser/1".into()),
            ..request(&format!("{base}/a.bin"))
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), from_a_browser).await else {
            panic!()
        };
        assert_eq!(ended(&engine, id).await.state, JobState::Completed);

        let mut config = DownloadConfig::new("https://x.invalid/", PathBuf::new());
        let own = config.http.user_agent.clone();
        says_who(&mut config, Some("two\r\nlines: here"));
        says_who(&mut config, Some(""));
        says_who(&mut config, None);
        assert_eq!(config.http.user_agent, own);
    }

    #[tokio::test]
    async fn a_file_being_looked_over_cannot_be_stopped_and_fetched_again() {
        let (_dir, engine) = engine();
        let id = JobId(1);
        let mut job = gone_quiet("https://files.example.invalid/a.zip", ZERO);
        job.stage = Stage::Finishing;
        engine.inner.jobs.lock().await.insert(id, job);
        assert!(matches!(engine.pause(id).await, Response::Rejected { .. }));
        let elsewhere = "https://files.example.invalid/b.zip".to_owned();
        let reply = engine.refresh_url(id, elsewhere, None, None).await;
        assert!(matches!(reply, Response::Rejected { .. }));
        assert_eq!(engine.inner.jobs.lock().await[&id].status.state, JobState::Running);

        // Nor one that was over before the button was reached.
        engine.inner.jobs.lock().await.get_mut(&id).unwrap().status.state = JobState::Completed;
        assert!(matches!(engine.cancel(id).await, Response::Rejected { .. }));
    }

    #[test]
    fn the_program_that_sends_a_file_is_not_the_name_of_it() {
        for url in [
            "https://x.invalid/download.php?id=7",
            "https://x.invalid/get.ASPX",
            "https://x.invalid/files/",
            "https://x.invalid/files/7f3a",
        ] {
            assert!(!names_a_file(url), "{url}");
        }
        for url in ["https://x.invalid/a.zip", "https://x.invalid/My%20Film.mkv?token=1"] {
            assert!(names_a_file(url), "{url}");
        }
    }

    #[tokio::test]
    async fn an_old_failure_does_not_stop_the_computer_being_switched_off() {
        let (_dir, engine) = engine();
        let settings = Settings { post_action: PostActionSetting::Sleep, ..Default::default() };
        *engine.inner.settings.lock().await = settings;
        let ended_as = |state, stage| {
            let mut job = gone_quiet("https://files.example.invalid/a.bin", ZERO);
            job.status.state = state;
            job.stage = stage;
            job
        };

        let mut jobs = engine.inner.jobs.lock().await;
        jobs.insert(JobId(1), ended_as(JobState::Failed, Stage::Idle));
        jobs.insert(JobId(2), ended_as(JobState::Completed, Stage::Finishing));
        drop(jobs);
        assert!(maybe_arm(&engine.inner).await.unwrap().1, "tonight's download arrived");

        let failed_tonight = ended_as(JobState::Failed, Stage::Fetching);
        engine.inner.jobs.lock().await.insert(JobId(3), failed_tonight);
        assert!(!maybe_arm(&engine.inner).await.unwrap().1, "and this one did not");
    }

    #[tokio::test]
    async fn a_download_somebody_paused_is_still_paused_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let first = engine_with_store(dir.path(), Arc::clone(&store));
        let mut ids = Vec::new();
        for name in ["held", "going"] {
            let one = request(&format!("http://127.0.0.1:9/{name}.bin"));
            let Response::Accepted { id } = first.enqueue(&desktop(), one).await else {
                panic!("expected it to be taken");
            };
            ids.push(id);
        }
        first.pause(ids[0]).await;

        // Restarted twice, because the first time through is what used to
        // decide the second.
        for _ in 0..2 {
            store.requeue_interrupted().unwrap();
            let again = engine_with_store(dir.path(), Arc::clone(&store));
            set_resume_on_start(&again, true).await;
            let restored = again.restore_interrupted().await;
            assert_eq!((restored.ids.len(), restored.unfinished), (2, 2));

            let Response::Status { jobs } = again.status(None).await else {
                panic!("expected a listing");
            };
            let state = |name: &str| jobs.iter().find(|job| job.filename == name).unwrap().state;
            assert_eq!(state("held.bin"), JobState::Paused, "nobody asked for it to go on");
            assert_ne!(state("going.bin"), JobState::Paused, "this one was only interrupted");
        }
    }

    #[tokio::test]
    async fn a_stream_is_listed_under_the_name_its_video_will_have() {
        let (_dir, engine) = engine();
        let one = request("http://127.0.0.1:9/the-talk/master.m3u8");
        let Response::Accepted { id } = engine.enqueue(&desktop(), one).await else {
            panic!("expected it to be taken");
        };
        let Response::Status { jobs } = engine.status(Some(id)).await else {
            panic!("expected a listing");
        };
        assert_eq!(jobs[0].filename, "the-talk.mp4");
    }

    #[tokio::test]
    async fn a_restored_download_can_be_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let row = store
            .add_job(&idm_store::NewJob {
                url: "http://127.0.0.1:9/big.bin".into(),
                filename: "big.bin".into(),
                output_dir: dir.path().join("downloads").display().to_string(),
                ..Default::default()
            })
            .unwrap();
        store.set_job_state(row, idm_store::JobState::Running, None).unwrap();
        store.requeue_interrupted().unwrap();

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        set_resume_on_start(&engine, false).await;
        engine.restore_interrupted().await;

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        let id = jobs[0].id;

        assert!(matches!(engine.resume(id).await, Response::Accepted { .. }));
        assert_eq!(engine.outstanding().await, 1, "resuming should hand it a slot");
    }

    #[tokio::test]
    async fn a_cancelled_download_can_be_resumed_from_its_history_row() {
        // Cancelling aborts the task that would otherwise drop this job's row
        // mapping on its way out. Left behind, the mapping made the row look
        // live for the rest of the process, and History's Resume refused to
        // start a download it believed was already going -- so a cancelled
        // download could not be resumed again until the app was restarted.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let row = store
            .add_job(&idm_store::NewJob {
                url: "http://127.0.0.1:9/big.bin".into(),
                filename: "big.bin".into(),
                output_dir: dir.path().join("downloads").display().to_string(),
                ..Default::default()
            })
            .unwrap();
        store.set_job_state(row, idm_store::JobState::Running, None).unwrap();
        store.requeue_interrupted().unwrap();

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        set_resume_on_start(&engine, false).await;
        engine.restore_interrupted().await;

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        let id = jobs[0].id;

        assert!(matches!(engine.cancel(id).await, Response::Accepted { .. }));
        assert!(
            matches!(engine.resume_history(row, None).await, Response::Accepted { .. }),
            "a cancelled download must be resumable from the row it left in History",
        );
    }

    /// Makes a failed row in History, the way an expired link leaves one.
    fn failed_row(dir: &std::path::Path, store: &idm_store::Store, url: &str) -> i64 {
        let row = store
            .add_job(&idm_store::NewJob {
                url: url.into(),
                filename: "big.bin".into(),
                output_dir: dir.join("downloads").display().to_string(),
                ..Default::default()
            })
            .unwrap();
        store.set_job_state(row, idm_store::JobState::Failed, None).unwrap();
        row
    }

    #[tokio::test]
    async fn a_failed_download_can_be_picked_up_at_a_new_address() {
        // The case the whole refresh-address feature exists for: the bytes
        // on disk are fine and only the way back to the rest of them has
        // gone stale. Reachable from History, because a download that failed
        // is not in the job list any more -- and after a restart was never
        // in it.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let row = failed_row(dir.path(), &store, "http://127.0.0.1:9/expired.bin?sig=old");

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        let fresh = "http://127.0.0.1:9/expired.bin?sig=new".to_owned();
        assert!(matches!(
            engine.resume_history(row, Some(fresh.clone())).await,
            Response::Accepted { .. }
        ));

        let Response::Status { jobs } = engine.status(None).await else { panic!("status") };
        assert_eq!(jobs[0].url, fresh, "it should be going to the new address");
        assert_eq!(
            store.job(row).unwrap().unwrap().url,
            fresh,
            "and the row should keep it, so a second go does not use the dead one",
        );
    }

    #[tokio::test]
    async fn a_new_address_from_history_is_vetted_like_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let row = failed_row(dir.path(), &store, "http://127.0.0.1:9/expired.bin");

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        for bad in ["", "javascript:alert(1)", "not a url at all"] {
            assert!(
                matches!(
                    engine.resume_history(row, Some(bad.into())).await,
                    Response::Rejected { .. }
                ),
                "{bad} should be refused",
            );
        }
        assert_eq!(
            store.job(row).unwrap().unwrap().url,
            "http://127.0.0.1:9/expired.bin",
            "a refused address must not have been written to the row",
        );
    }

    #[tokio::test]
    async fn picking_up_from_history_without_an_address_keeps_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let row = failed_row(dir.path(), &store, "http://127.0.0.1:9/still-good.bin");

        let engine = engine_with_store(dir.path(), Arc::clone(&store));
        assert!(matches!(engine.resume_history(row, None).await, Response::Accepted { .. }));

        let Response::Status { jobs } = engine.status(None).await else { panic!("status") };
        assert_eq!(jobs[0].url, "http://127.0.0.1:9/still-good.bin");
    }

    #[tokio::test]
    async fn resuming_something_already_running_is_refused_rather_than_doubled() {
        let (_dir, engine) = engine();
        let Response::Accepted { id } =
            engine.enqueue(&desktop(), request("http://127.0.0.1:9/big.bin")).await
        else {
            panic!("expected the job to be accepted");
        };
        assert!(matches!(engine.resume(id).await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn resuming_an_unknown_download_is_refused() {
        let (_dir, engine) = engine();
        assert!(matches!(engine.resume(JobId(999)).await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn a_video_is_sorted_into_its_own_folder() {
        // The wiring, not the classifier: category.rs has its own tests, and
        // they would all pass with nothing calling it.
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, true).await;

        let request = DownloadRequest {
            url: "https://example.invalid/holiday.mp4".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };

        let directory = output_dir_of(&engine, id).await;
        assert!(directory.ends_with("Video"), "{directory}");
    }

    /// Sets the download folder through the same path the window uses.
    async fn set_download_dir(engine: &Arc<Engine>, client: &ClientInfo, dir: &str) -> Response {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.download_dir = dir.to_owned();
        engine.handle(client, Request::SetSettings(settings)).await
    }

    #[tokio::test]
    async fn everything_the_browser_is_refused_the_web_interface_is_refused_too() {
        // The point of the refactor, written as a test so it stays true.
        // Each of these is about the machine rather than about a download,
        // and the only thing that made them safe was that the browser was
        // the one client that was not the person sitting here. It is not
        // the only one any more.
        let (_dir, engine) = engine();
        let requests = || {
            vec![
                Request::ListQueues,
                Request::SetQueue { name: "x".into(), max_concurrent: 1 },
                Request::ListBandwidthRules,
                Request::ListCredentials,
                Request::ListSidecars,
                Request::ListPairings,
                Request::SetSettings(Settings::default()),
                Request::PeekArchive { url: "https://example.invalid/x.zip".into() },
                Request::GrabLinks {
                    url: "https://example.invalid/".into(),
                    follow: idm_ipc::GrabDepth::ThisPage,
                },
                Request::ExportList,
                Request::ImportList {
                    name: "x.txt".into(),
                    text: "https://example.invalid/x.bin".into(),
                    queue: None,
                },
                // The three that used to slip through, because their
                // handlers never took a client to check. The first two
                // carry a replacement address for a download that already
                // exists, which is the worst shape in the protocol: the
                // file keeps the name the user approved and the bytes come
                // from somewhere else.
                Request::RefreshUrl {
                    id: JobId(1),
                    url: "https://elsewhere.invalid/x.bin".into(),
                    referrer: None,
                    cookies: None,
                },
                Request::ResumeFromHistory {
                    row_id: 1,
                    url: Some("https://elsewhere.invalid/x.bin".into()),
                },
                // And this one hands out the download folder, the proxy
                // address and the program a finished download runs.
                Request::GetSettings,
                Request::CancelPostAction,
                Request::Dismiss { id: JobId(1) },
            ]
        };

        for (client, who) in [(browser(), "the browser"), (remote(), "the web interface")] {
            for request in requests() {
                let name = format!("{request:?}");
                let reply = engine.handle(&client, request).await;
                assert!(
                    matches!(reply, Response::Rejected { .. }),
                    "{who} was allowed {name}: {reply:?}",
                );
            }
        }
    }

    #[tokio::test]
    async fn the_browser_cannot_read_or_write_the_download_list() {
        // One says what this person is fetching and from where; the other
        // turns a block of text into any number of downloads.
        let (_dir, engine) = engine();
        assert!(matches!(
            engine.handle(&browser(), Request::ExportList).await,
            Response::Rejected { .. }
        ));
        let importing = Request::ImportList {
            name: "list.txt".into(),
            text: "https://example.invalid/x.bin".into(),
            queue: None,
        };
        assert!(matches!(engine.handle(&browser(), importing).await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn a_list_of_addresses_is_queued() {
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;

        let importing = Request::ImportList {
            name: "list.txt".into(),
            text: "# mine
https://example.invalid/a.bin
https://example.invalid/b.bin
"
            .into(),
            queue: None,
        };
        match engine.handle(&desktop(), importing).await {
            Response::Imported { added, skipped } => assert_eq!((added, skipped), (2, 0)),
            other => panic!("expected an import, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_file_with_no_addresses_in_it_is_refused() {
        // Rather than reported as importing nothing, which looks like a
        // success and leaves somebody wondering where their downloads went.
        let (_dir, engine) = engine();
        let importing = Request::ImportList {
            name: "notes.txt".into(),
            text: "shopping list
milk
"
            .into(),
            queue: None,
        };
        assert!(matches!(engine.handle(&desktop(), importing).await, Response::Rejected { .. }));
    }

    #[tokio::test]
    async fn what_is_exported_can_be_imported_again() {
        // The join the two halves are for. list.rs round-trips its own
        // format in its own tests; this is about the engine filling it from
        // real downloads and reading real downloads back out of it.
        // With a store, because mirrors live on the row rather than in
        // the live job map -- which is also why the export reads the store.
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::in_memory().unwrap());
        let engine = engine_with_store(dir.path(), store);
        occupy_the_slot(&engine).await;

        let request = DownloadRequest {
            url: "https://example.invalid/film.mp4".into(),
            mirrors: vec!["https://mirror.invalid/film.mp4".into()],
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        assert!(matches!(engine.enqueue(&desktop(), request).await, Response::Accepted { .. }));

        let Response::Listed { text, items } = engine.handle(&desktop(), Request::ExportList).await
        else {
            panic!("expected a list");
        };
        assert!(items >= 1, "{text}");
        assert!(text.contains("https://mirror.invalid/film.mp4"), "{text}");

        let (read, _) = crate::list::read("downloads.txt", &text);
        let film = read
            .iter()
            .find(|item| item.url == "https://example.invalid/film.mp4")
            .expect("the download should be in the list");
        assert_eq!(film.mirrors, vec!["https://mirror.invalid/film.mp4"]);
        assert_eq!(film.filename.as_deref(), Some("film.mp4"));
    }

    /// Sets the post-download hook through the same path the window uses.
    async fn set_hook(engine: &Arc<Engine>, program: &str) -> Response {
        let mut settings = match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => settings,
            other => panic!("expected settings, got {other:?}"),
        };
        settings.hook_program = program.to_owned();
        engine.handle(&desktop(), Request::SetSettings(settings)).await
    }

    #[tokio::test]
    async fn a_hook_that_is_not_an_exe_is_refused_when_it_is_set() {
        // hook.rs has its own tests for every rule. This one is only about
        // the rules being reached from the request, because a validator
        // nothing calls would pass all of them.
        let (dir, engine) = engine();
        let batch = dir.path().join("after.bat");
        std::fs::write(&batch, b"echo hi").unwrap();

        let outcome = set_hook(&engine, &batch.display().to_string()).await;
        match outcome {
            Response::Rejected { reason } => assert!(reason.contains(".exe"), "{reason}"),
            other => panic!("a batch file must not be accepted as a hook: {other:?}"),
        }

        match engine.handle(&desktop(), Request::GetSettings).await {
            Response::Settings(settings) => assert_eq!(settings.hook_program, ""),
            other => panic!("expected settings, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_hook_inside_the_download_folder_is_refused_when_it_is_set() {
        let (dir, engine) = engine();
        // The engine's own default folder, which is a download folder even
        // when the setting naming one is empty.
        let program = dir.path().join("downloads");
        std::fs::create_dir_all(&program).unwrap();
        let program = program.join("after.exe");
        std::fs::write(&program, b"MZ").unwrap();

        match set_hook(&engine, &program.display().to_string()).await {
            Response::Rejected { reason } => {
                assert!(reason.contains("downloads are saved"), "{reason}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_chosen_folder_is_where_the_next_download_goes() {
        // The wiring, not the validator: folder.rs has its own tests, and
        // they would all pass with nothing reading the setting.
        let (dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, false).await;

        let chosen = dir.path().join("elsewhere");
        let outcome = set_download_dir(&engine, &desktop(), &chosen.display().to_string()).await;
        assert!(matches!(outcome, Response::Settings(_)), "{outcome:?}");

        let request = DownloadRequest {
            url: "https://example.invalid/setup.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };

        let directory = output_dir_of(&engine, id).await;
        assert_eq!(directory, chosen.display().to_string());
        assert!(!directory.contains("downloads"), "went to the default instead: {directory}");
    }

    #[tokio::test]
    async fn sorting_still_applies_inside_a_chosen_folder() {
        // Two settings that have to compose: the category is a subfolder of
        // whichever folder was chosen, not of the default.
        let (dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, true).await;
        let chosen = dir.path().join("elsewhere");
        set_download_dir(&engine, &desktop(), &chosen.display().to_string()).await;

        let request = DownloadRequest {
            url: "https://example.invalid/holiday.mp4".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };
        let directory = output_dir_of(&engine, id).await;
        assert_eq!(directory, chosen.join("Video").display().to_string());
    }

    #[tokio::test]
    async fn a_download_already_queued_keeps_the_folder_it_was_given() {
        // Its part file and journal are already there; changing the setting
        // must not strand them.
        let (dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, false).await;

        let request = DownloadRequest {
            url: "https://example.invalid/first.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };
        let before = output_dir_of(&engine, id).await;

        set_download_dir(&engine, &desktop(), &dir.path().join("later").display().to_string())
            .await;
        assert_eq!(output_dir_of(&engine, id).await, before);
    }

    #[tokio::test]
    async fn the_browser_cannot_choose_where_downloads_go() {
        // The reason this setting is guarded at all: a page that could pick
        // the folder could pick the Startup folder.
        let (dir, engine) = engine();
        let outcome =
            set_download_dir(&engine, &browser(), &dir.path().join("x").display().to_string())
                .await;
        assert!(matches!(outcome, Response::Rejected { .. }), "{outcome:?}");
        assert!(!dir.path().join("x").exists(), "refused, but the folder was created anyway");
    }

    #[tokio::test]
    async fn an_unusable_folder_is_refused_and_not_stored() {
        let (_dir, engine) = engine();
        let outcome = set_download_dir(&engine, &desktop(), r"not\a\full\path").await;
        let Response::Rejected { reason } = outcome else { panic!("expected a refusal") };
        assert!(reason.contains("full path"), "{reason}");

        // And the stored value is untouched, so one bad entry does not
        // quietly redirect later downloads.
        let Response::Settings(current) = engine.handle(&desktop(), Request::GetSettings).await
        else {
            panic!("expected settings");
        };
        assert_eq!(current.download_dir, "");
    }

    #[tokio::test]
    async fn a_folder_that_has_gone_away_is_a_refusal_not_a_silent_fallback() {
        // A drive unplugged since the folder was chosen. Files appearing
        // somewhere other than where the person was told would be worse.
        let (dir, engine) = engine();
        let chosen = dir.path().join("usb");
        set_download_dir(&engine, &desktop(), &chosen.display().to_string()).await;

        // Replace the folder with a file, so it can neither be used nor
        // recreated, on any platform.
        std::fs::remove_dir_all(&chosen).unwrap();
        std::fs::write(&chosen, b"gone").unwrap();

        let request = DownloadRequest {
            url: "https://example.invalid/a.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let outcome = engine.enqueue(&desktop(), request).await;
        let Response::Rejected { reason } = outcome else { panic!("expected a refusal") };
        assert!(reason.contains("not available"), "{reason}");
    }

    #[tokio::test]
    async fn an_old_settings_file_without_the_field_still_loads() {
        // The bug this struct-level default exists for: a file written before
        // a field existed must not be thrown away on every start.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"browser_integration":false,"max_concurrent_downloads":3}"#)
            .unwrap();
        let engine = Engine::with_settings_file(dir.path().join("downloads"), 8, file);

        let Response::Settings(loaded) = engine.handle(&desktop(), Request::GetSettings).await
        else {
            panic!("expected settings");
        };
        assert!(!loaded.browser_integration, "an old choice was discarded");
        assert_eq!(loaded.max_concurrent_downloads, 3);
        assert_eq!(loaded.download_dir, "");
    }

    #[tokio::test]
    async fn an_unrecognised_file_stays_in_the_download_folder() {
        // Not a junk folder: it goes where someone will look for it.
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, true).await;

        let request = DownloadRequest {
            url: "https://example.invalid/firmware.rom".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };

        let directory = output_dir_of(&engine, id).await;
        assert!(!directory.ends_with("Video"), "{directory}");
        assert!(directory.ends_with("downloads"), "{directory}");
    }

    #[tokio::test]
    async fn sorting_can_be_switched_off() {
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;
        set_sorting(&engine, false).await;

        let request = DownloadRequest {
            url: "https://example.invalid/holiday.mp4".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };

        let directory = output_dir_of(&engine, id).await;
        assert!(directory.ends_with("downloads"), "{directory}");
    }

    #[tokio::test]
    async fn a_numbered_range_becomes_one_job_each() {
        // Again the wiring: batch.rs is tested on its own, and the engine
        // could have ignored it entirely.
        let (_dir, engine) = engine();
        set_limit(&engine, 1).await;

        let request = DownloadRequest {
            url: "https://example.invalid/page-[1-5].jpg".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        assert!(matches!(
            engine.enqueue_batch(&desktop(), request).await,
            Response::Accepted { .. }
        ));

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        assert_eq!(jobs.len(), 5, "one job per number in the range");
        assert!(jobs.iter().any(|job| job.url.ends_with("page-1.jpg")));
        assert!(jobs.iter().any(|job| job.url.ends_with("page-5.jpg")));
    }

    #[tokio::test]
    async fn brackets_in_a_link_from_a_page_are_part_of_its_name() {
        let (_dir, engine) = engine();
        let client = browser();
        pair(&engine, &client).await;
        let url = "https://example.invalid/Series [01-12].zip";
        let request = DownloadRequest { url: url.into(), ..Default::default() };
        engine.enqueue_batch(&client, request.clone()).await;
        let Response::Status { jobs } = engine.status(None).await else { panic!() };
        assert_eq!(jobs.len(), 1);

        // Nor when that file is asked for a second time in the window.
        let url = "https://example.invalid/Other [01-12].zip".into();
        let request = DownloadRequest { again: true, url, ..request };
        engine.enqueue_batch(&desktop(), request).await;
        let Response::Status { jobs } = engine.status(None).await else { panic!() };
        assert_eq!(jobs.len(), 2);
    }

    #[tokio::test]
    async fn a_url_with_no_range_still_makes_exactly_one_job() {
        let (_dir, engine) = engine();
        let request = DownloadRequest {
            url: "https://example.invalid/single.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        engine.enqueue_batch(&desktop(), request).await;

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        assert_eq!(jobs.len(), 1);
    }

    #[tokio::test]
    async fn an_oversized_range_is_refused_without_queueing_any_of_it() {
        // Reachable from a browser extension, so a refusal has to leave
        // nothing behind rather than queue until it hits the limit.
        let (_dir, engine) = engine();
        let request = DownloadRequest {
            url: "https://example.invalid/[1-50000].bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        assert!(matches!(
            engine.enqueue_batch(&desktop(), request).await,
            Response::Rejected { .. }
        ));

        let Response::Status { jobs } = engine.status(None).await else {
            panic!("expected a listing");
        };
        assert!(jobs.is_empty(), "a refused batch should queue nothing");
    }

    /// Reads a job's state without going through the status listing.
    async fn state_of(engine: &Arc<Engine>, id: JobId) -> JobState {
        engine.inner.jobs.lock().await.get(&id).expect("the job should exist").status.state
    }

    #[tokio::test]
    async fn a_paused_download_can_be_resumed() {
        // The bug this guards: `pump` used to take the config out of the
        // record when a job started, so pausing left nothing to start again
        // and Resume answered "that download cannot be resumed". The button
        // was there, the bytes were there, and the two could not be joined.
        let (_dir, engine) = engine();
        let Response::Accepted { id } =
            engine.enqueue(&desktop(), request("http://127.0.0.1:9/held.bin")).await
        else {
            panic!("expected the job to be accepted");
        };

        assert!(matches!(engine.pause(id).await, Response::Accepted { .. }), "pause");
        assert_eq!(state_of(&engine, id).await, JobState::Paused);

        let resumed = engine.resume(id).await;
        assert!(matches!(resumed, Response::Accepted { .. }), "resume refused: {resumed:?}");
        assert_ne!(
            state_of(&engine, id).await,
            JobState::Paused,
            "resuming should take it out of paused"
        );
    }

    #[tokio::test]
    async fn pausing_keeps_the_bytes_and_cancelling_throws_them_away() {
        // The whole difference between the two buttons. Pause has to leave
        // the part file so resuming continues; cancel has to remove it so a
        // later download of the same thing starts clean rather than
        // appending to an abandoned stub.
        let (dir, engine) = engine();
        let downloads = dir.path().join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();

        for (label, cancel_it) in [("kept", false), ("gone", true)] {
            let url = format!("http://127.0.0.1:9/{label}.bin");
            let Response::Accepted { id } = engine.enqueue(&desktop(), request(&url)).await else {
                panic!("expected the job to be accepted");
            };
            // Stand in for the writer having started: the engine must not
            // depend on whether bytes happened to land before the click.
            let part = downloads.join(format!("{label}.bin.idmpart"));
            std::fs::write(&part, b"partial").unwrap();

            if cancel_it {
                engine.cancel(id).await;
                assert!(!part.exists(), "cancel should remove the part file");
            } else {
                engine.pause(id).await;
                assert!(part.exists(), "pause must keep the part file");
            }
        }
    }

    #[tokio::test]
    async fn asking_for_the_same_download_again_continues_it() {
        // What a user does when a download stops: go back to the page and
        // click it again. That used to produce "file (1)" beside a
        // half-finished "file" and abandon the work already done.
        let (_dir, engine) = engine();
        let url = "https://example.invalid/big-file.zip";

        let Response::Accepted { id: first } = engine.enqueue(&desktop(), request(url)).await
        else {
            panic!("expected the job to be accepted");
        };
        engine.pause(first).await;
        assert_eq!(state_of(&engine, first).await, JobState::Paused);

        let Response::Accepted { id: again } = engine.enqueue(&desktop(), request(url)).await
        else {
            panic!("the repeat request should be accepted");
        };

        assert_eq!(again, first, "it should be the same download, not a second one");
        assert_eq!(engine.inner.jobs.lock().await.len(), 1, "no second job");
        assert_ne!(state_of(&engine, first).await, JobState::Paused, "and it should be going");
    }

    #[tokio::test]
    async fn a_finished_download_is_not_resumed_by_asking_again() {
        // The other half of the rule: asking for something already on disk
        // is a request for another copy, not a resume of a finished job.
        let (_dir, engine) = engine();
        let url = "https://example.invalid/done.bin";
        let Response::Accepted { id } = engine.enqueue(&desktop(), request(url)).await else {
            panic!("expected the job to be accepted");
        };
        engine.inner.jobs.lock().await.get_mut(&id).unwrap().status.state = JobState::Completed;

        let Response::Accepted { id: second } = engine.enqueue(&desktop(), request(url)).await
        else {
            panic!("expected a fresh job");
        };
        assert_ne!(second, id, "a finished download should not be reopened");
    }

    #[tokio::test]
    async fn refreshing_the_link_keeps_the_download_and_changes_its_address() {
        // For an expired signed URL: the bytes are still good, only the way
        // back to the rest of them has gone stale.
        let (_dir, engine) = engine();
        let Response::Accepted { id } =
            engine.enqueue(&desktop(), request("https://old.invalid/f.bin")).await
        else {
            panic!("expected the job to be accepted");
        };
        engine.pause(id).await;

        let fresh = "https://new.invalid/f.bin?sig=abc";
        assert!(
            matches!(
                engine.refresh_url(id, fresh.into(), None, None).await,
                Response::Accepted { .. }
            ),
            "refresh"
        );

        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("still there");
        assert_eq!(job.config.url, fresh, "the engine should fetch from the new address");
        assert_eq!(job.status.url, fresh, "and the window should show it");
        assert_eq!(job.status.filename, "f.bin", "the destination must not move");
    }

    #[test]
    fn only_a_page_with_no_length_is_worth_handing_to_yt_dlp() {
        use crate::failure::Kind;
        let page = "https://example.invalid/watch?v=x";
        assert!(worth_asking_yt_dlp(Kind::DownloadUnknownSize, page));

        // Everything yt-dlp would not improve. Asking it would turn a
        // quick, accurate refusal into a slow one.
        for kind in [
            Kind::HttpNotFound,
            Kind::ServerRangesUnsupported,
            Kind::Unclassified,
            Kind::StorageInsufficientSpace,
        ] {
            assert!(!worth_asking_yt_dlp(kind, page), "{kind:?}");
        }
    }

    #[test]
    fn schemes_the_engine_has_its_own_answers_for_are_left_alone() {
        use crate::failure::Kind;
        for url in [
            "ftp://example.invalid/f.bin",
            "sftp://example.invalid/f.bin",
            "magnet:?xt=urn:btih:abc",
            "file:///C:/x.bin",
        ] {
            assert!(!worth_asking_yt_dlp(Kind::DownloadUnknownSize, url), "{url}");
        }
    }

    #[tokio::test]
    async fn a_refreshed_link_can_bring_fresh_cookies_with_it() {
        // A signed link and the cookie that authorises it usually expire
        // together, so replacing only the address earns the same refusal a
        // moment later.
        let (_dir, engine) = engine();
        let mut first = request("https://old.invalid/f.bin");
        first.cookies = Some("session=stale".into());
        first.referrer = Some("https://old.invalid/page".into());
        let Response::Accepted { id } = engine.enqueue(&desktop(), first).await else {
            panic!("expected the job to be accepted");
        };
        engine.pause(id).await;

        engine
            .refresh_url(
                id,
                "https://new.invalid/f.bin?sig=abc".into(),
                Some("https://new.invalid/page".into()),
                Some("session=fresh".into()),
            )
            .await;

        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("still there");
        assert_eq!(job.config.cookies.as_deref(), Some("session=fresh"));
        assert_eq!(job.config.referrer.as_deref(), Some("https://new.invalid/page"));
    }

    #[tokio::test]
    async fn a_refreshed_link_on_its_own_keeps_the_headers_it_had() {
        // Pasting an address and nothing else means "the headers are still
        // good". Clearing them would turn one expired thing into two, on
        // the download somebody is trying to rescue.
        let (_dir, engine) = engine();
        let mut first = request("https://old.invalid/f.bin");
        first.cookies = Some("session=good".into());
        first.referrer = Some("https://old.invalid/page".into());
        let Response::Accepted { id } = engine.enqueue(&desktop(), first).await else {
            panic!("expected the job to be accepted");
        };
        engine.pause(id).await;

        engine.refresh_url(id, "https://new.invalid/f.bin".into(), None, None).await;

        let jobs = engine.inner.jobs.lock().await;
        let job = jobs.get(&id).expect("still there");
        assert_eq!(job.config.cookies.as_deref(), Some("session=good"), "cookies kept");
        assert_eq!(job.config.referrer.as_deref(), Some("https://old.invalid/page"));
    }

    #[tokio::test]
    async fn a_refreshed_link_is_vetted_like_any_other() {
        // A refreshed address is no more trustworthy than the first one.
        let (_dir, engine) = engine();
        let Response::Accepted { id } =
            engine.enqueue(&desktop(), request("https://ok.invalid/f.bin")).await
        else {
            panic!("expected the job to be accepted");
        };
        for hostile in ["file:///C:/Windows/system.ini", "javascript:alert(1)", "not a url"] {
            assert!(
                matches!(
                    engine.refresh_url(id, hostile.into(), None, None).await,
                    Response::Rejected { .. }
                ),
                "{hostile} should be refused"
            );
        }
    }

    #[test]
    fn the_wait_before_reconnecting_grows_but_stays_short() {
        // Long enough not to hammer a server, short enough that a laptop
        // rejoining the Wi-Fi picks up in seconds rather than minutes.
        let delays: Vec<u64> = (1..=6).map(|n| retry_delay(n).as_secs()).collect();
        assert!(delays.windows(2).all(|w| w[1] >= w[0]), "should not go backwards: {delays:?}");
        assert!(delays.iter().all(|d| *d <= 15), "none should be long: {delays:?}");
        assert!(delays[0] <= 5, "the first retry should be quick: {delays:?}");
    }

    #[tokio::test]
    async fn two_downloads_of_the_same_name_do_not_fight_over_it() {
        // Not exotic: setup.exe from two different sites. Before this, both
        // wrote one part file and one of them failed at the rename.
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;

        let mut names = Vec::new();
        for site in ["a", "b", "c"] {
            let request = DownloadRequest {
                // Different sites, same filename -- which is what the
                // comment above always described. One address three times
                // is a repeat request, and now continues the first.
                url: format!("https://{site}.invalid/setup.exe"),
                size_hint: Some(10 << 20),
                ..Default::default()
            };
            let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
                panic!("expected the job to be accepted");
            };
            let jobs = engine.inner.jobs.lock().await;
            names.push(jobs.get(&id).unwrap().status.filename.clone());
        }

        assert_eq!(names[0], "setup.exe");
        assert_eq!(names[1], "setup (1).exe", "the counter goes before the extension");
        assert_eq!(names[2], "setup (2).exe");
    }

    #[tokio::test]
    async fn a_counter_keeps_the_extension_where_a_program_expects_it() {
        assert_eq!(numbered("report.pdf", 1), "report (1).pdf");
        assert_eq!(numbered("archive.tar.gz", 2), "archive.tar (2).gz");
        // No extension, and a name that is nothing but one.
        assert_eq!(numbered("README", 1), "README (1)");
        assert_eq!(numbered(".gitignore", 1), ".gitignore (1)");
    }

    #[tokio::test]
    async fn a_finished_download_gives_its_name_back() {
        // Otherwise every later download of the same name is numbered for
        // the life of the process, even once the first has finished.
        let (_dir, engine) = engine();
        occupy_the_slot(&engine).await;

        let request = DownloadRequest {
            url: "https://example.invalid/once.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };
        release_claim(&engine.inner, id).await;

        let request = DownloadRequest {
            url: "https://example.invalid/once.bin".into(),
            size_hint: Some(10 << 20),
            ..Default::default()
        };
        let Response::Accepted { id } = engine.enqueue(&desktop(), request).await else {
            panic!("expected the job to be accepted");
        };
        let jobs = engine.inner.jobs.lock().await;
        assert_eq!(jobs.get(&id).unwrap().status.filename, "once.bin");
    }
}
