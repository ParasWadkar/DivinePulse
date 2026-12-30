//! A speed limit shared by every download.
//!
//! A reader is charged for the chunk it just received, at once, and waits
//! until that has been paid off before reading again. Charged and then made
//! to wait, rather than waiting for the allowance first, because a chunk can
//! be larger than the allowance ever gets: insisting on having the whole
//! amount before handing any of it out would wait for ever.
//!
//! What is owed is kept for each download by itself, and the allowance is
//! divided evenly between those that owe anything. With one debt for all, a
//! reader waited for everybody's, so whoever read in the largest chunks over
//! the most connections had nearly the whole of it: a video beside an
//! ordinary download was not slowed, it stopped. One that needs less than
//! its part leaves the rest to the others.
//!
//! The waiting happens between reads, which is what makes it a real limit
//! rather than a delay. While a reader sleeps it is not polling the
//! response, so hyper stops draining the socket, the TCP receive window
//! closes and the server slows itself down. Nothing is downloaded at full
//! speed and then held back; it simply is not fetched any faster.
//!
//! A reader pays for its next chunk along with the one it has, guessing how
//! large that will be: see [`Reader`]. Paying only for what has arrived leaves every reader one chunk ahead of the limit, and a chunk
//! grows to several hundred kilobytes on a quick line. Sixteen connections
//! each one of those ahead took six megabytes nobody had allowed, which at
//! 500 KB/s was the first quarter of a minute.
//!
//! There is one limiter for the whole engine, because a limit exists so
//! that downloading does not take over the connection and the connection is
//! shared by everything — four downloads under a per-download 5 MB/s is
//! 20 MB/s, which is not what anybody asked for.
//!
//! A download may still be given a tighter limit of its own, and that one
//! sits *inside* the shared one rather than beside it: see
//! [`RateLimiter::within`]. Every byte is charged to both, so a job limit
//! can only ever slow a download further. The alternative — swapping the
//! shared limiter out for the job's — would let a download with its own
//! limit of 10 MB/s ignore a global ceiling of 1, which is the opposite of
//! what setting a ceiling means.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use tokio::time::Instant;

/// How much unused allowance may build up while nothing is downloading.
///
/// Small, so a download that starts after an idle spell does not get a
/// multi-second burst at full speed — which is precisely what the person
/// who set a limit was trying to prevent. A quarter of a second's worth.
const BURST: Duration = Duration::from_millis(250);

/// The burst never falls below this, so a very low limit does not reduce
/// every read to a handful of bytes followed by a sleep.
const MIN_BURST_BYTES: f64 = 64.0 * 1024.0;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub struct RateLimiter {
    /// Bytes per second; zero means no limit.
    rate: AtomicU64,
    accounts: Mutex<Accounts>,
    /// Which account a narrower limiter's bytes go to in a wider one.
    id: u64,
    /// How many reads have had to wait.
    ///
    /// Not for display. A download measures how fast a host can go, and
    /// remembers the answer for next time; if the limit held anything back
    /// while it was measuring, that answer describes the limit rather than
    /// the host, and must not be kept.
    waits: AtomicU64,
    /// How many readers are sleeping off their debt at this moment.
    holding: AtomicU32,
    /// Everything that has come through, limited or not.
    passed: AtomicU64,
    /// A wider limit this one sits inside, charged for the same bytes.
    parent: RwLock<Option<Arc<RateLimiter>>>,
}

/// What one download owes. Both only ever grow, so a reader can wait for its
/// own place in the line: the point `paid` has to reach.
#[derive(Debug, Clone, Copy)]
struct Account {
    charged: f64,
    paid: f64,
}

struct Accounts {
    owing: HashMap<u64, Account>,
    /// Allowance nobody has needed yet.
    spare: f64,
    last: Instant,
    /// Where a new account starts counting. Past every one there has been, so
    /// a reader still waiting on an account that was settled, closed and
    /// opened again finds its place already paid.
    next: f64,
    /// Changes when all is forgiven, which ends every wait.
    era: u64,
}

impl Accounts {
    fn new() -> Self {
        Self { owing: HashMap::new(), spare: 0.0, last: Instant::now(), next: 0.0, era: 0 }
    }

    /// Pays out what has become due since the last look.
    fn catch_up(&mut self, rate: f64) {
        let now = Instant::now();
        let mut due = now.saturating_duration_since(self.last).as_secs_f64() * rate;
        self.last = now;
        // Evenly, and again with what the smaller debts had no use for.
        while due > 0.001 && !self.owing.is_empty() {
            let part = due / self.owing.len() as f64;
            for account in self.owing.values_mut() {
                let paid = part.min(account.charged - account.paid);
                account.paid += paid;
                due -= paid;
            }
            self.close_settled();
        }
        let ceiling = (rate * BURST.as_secs_f64()).max(MIN_BURST_BYTES);
        // Only what builds up by itself is held to the ceiling. What a reader
        // gave back had been waited for.
        if self.spare < ceiling {
            self.spare = (self.spare + due.max(0.0)).min(ceiling);
        }
    }

    fn close_settled(&mut self) {
        let next = &mut self.next;
        self.owing.retain(|_, account| {
            // Half a byte, because these are fractions being added up.
            let owes = account.charged - account.paid > 0.5;
            if !owes {
                *next = next.max(account.charged);
            }
            owes
        });
    }

    /// Adds `due` to an account and says where the reader now stands in it.
    fn charge(&mut self, id: u64, due: f64) -> f64 {
        let start = self.next;
        let account = self.owing.entry(id).or_insert(Account { charged: start, paid: start });
        account.charged += due;
        let place = account.charged;
        let from_spare = self.spare.min(due);
        account.paid += from_spare;
        self.spare -= from_spare;
        self.close_settled();
        place
    }

    fn give_back(&mut self, id: u64, unused: f64) {
        let mut left = unused;
        if let Some(account) = self.owing.get_mut(&id) {
            let paid = left.min(account.charged - account.paid);
            account.paid += paid;
            left -= paid;
        }
        self.spare += left;
        self.close_settled();
    }

    /// How long until `place` could be paid, if it is not already.
    fn wait(&self, id: u64, place: f64, rate: f64) -> Option<Duration> {
        let account = self.owing.get(&id)?;
        let left = place - account.paid;
        (left > 0.5).then(|| Duration::from_secs_f64(left * self.owing.len() as f64 / rate))
    }

    fn forgive(&mut self) {
        for account in self.owing.values() {
            self.next = self.next.max(account.charged);
        }
        self.owing.clear();
        self.spare = 0.0;
        self.last = Instant::now();
        self.era += 1;
    }
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter")
            .field("bytes_per_sec", &self.rate())
            .field("waits", &self.waits())
            .finish()
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(0)
    }
}

impl RateLimiter {
    /// A limiter at `bytes_per_sec`, or none at all for zero.
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            rate: AtomicU64::new(bytes_per_sec),
            accounts: Mutex::new(Accounts::new()),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            waits: AtomicU64::new(0),
            holding: AtomicU32::new(0),
            passed: AtomicU64::new(0),
            parent: RwLock::new(None),
        }
    }

    /// A limiter at `bytes_per_sec` that also answers to a wider one.
    ///
    /// For a limit on a single download. Every byte is charged to both, so
    /// this can only ever slow that download further -- it cannot buy it
    /// more than the shared ceiling allows. Zero means this one adds no
    /// limit of its own and only the wider one applies.
    pub fn within(bytes_per_sec: u64, parent: Arc<RateLimiter>) -> Self {
        Self { parent: RwLock::new(Some(parent)), ..Self::new(bytes_per_sec) }
    }

    /// Puts this inside another limit than it was, for a download that changed
    /// queue. Whatever is reading through it answers to the new one from its
    /// next chunk on.
    pub fn move_within(&self, parent: Arc<RateLimiter>) {
        *self.parent.write().unwrap_or_else(|poison| poison.into_inner()) = Some(parent);
    }

    fn parent(&self) -> Option<Arc<RateLimiter>> {
        self.parent.read().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// The lowest limit in force here or further out; zero for none. For a
    /// program that can only be told a number and not read through this.
    pub fn tightest(&self) -> u64 {
        let wider = self.parent().map_or(0, |parent| parent.tightest());
        match (self.rate(), wider) {
            (0, rate) | (rate, 0) => rate,
            (own, wider) => own.min(wider),
        }
    }

    /// Counting the wider limits too, because a download held up by the
    /// shared ceiling measured the ceiling just as surely as one held up by
    /// its own limit, and the measurement is equally not worth keeping.
    pub fn waits(&self) -> u64 {
        let mine = self.waits.load(Ordering::Relaxed);
        mine + self.parent().map_or(0, |parent| parent.waits())
    }

    /// Whether something reading through this limiter is being held back now,
    /// by this limit or by a wider one it sits inside.
    ///
    /// For telling a download that is quiet because it was told to be from
    /// one whose server has gone away.
    pub fn is_holding(&self) -> bool {
        self.holding.load(Ordering::Relaxed) > 0
    }

    /// Changes the limit, at once for whoever is waiting too.
    ///
    /// Nothing is carried over, so raising a limit cannot release a burst of
    /// allowance saved up under the old one, and lowering it does not leave
    /// anybody paying an old debt at the new rate.
    ///
    /// Nothing is done when it is the same limit, or being told it again
    /// every second would forgive a second's debt each time.
    pub fn set_rate(&self, bytes_per_sec: u64) {
        if self.rate.swap(bytes_per_sec, Ordering::Relaxed) == bytes_per_sec {
            return;
        }
        self.accounts().forgive();
    }

    /// Everything that has been read through this limiter, so that something
    /// the limit cannot reach by itself can be given what is left of it.
    pub fn passed(&self) -> u64 {
        self.passed.load(Ordering::Relaxed)
    }

    /// Counts `bytes` that came by a way this limiter does not see.
    pub fn note(&self, bytes: u64) {
        self.passed.fetch_add(bytes, Ordering::Relaxed);
    }

    fn accounts(&self) -> MutexGuard<'_, Accounts> {
        // Nothing done under it can fail half way.
        self.accounts.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Accounts for `bytes` just received, sleeping if they were too many.
    ///
    /// Free when there is no limit: the rate is checked before the lock, so
    /// an unlimited download never contends for it.
    pub async fn take(&self, bytes: usize) {
        self.pay(bytes, bytes as i64).await;
    }

    /// Charges `due` for `bytes` that arrived. They differ by what was paid
    /// for them beforehand, and by what is being paid for the next.
    async fn pay(&self, bytes: usize, due: i64) {
        /// Counts itself back out however this ends, being cancelled in the
        /// middle of a sleep included.
        struct Held<'a>(&'a AtomicU32);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.holding.fetch_add(1, Ordering::Relaxed);
        let _held = Held(&self.holding);

        self.charge(self.id, bytes, due).await;
        // Then every wider limit this one sits inside. Charged even when
        // this limiter is unlimited, or a download with no limit of its own
        // would slip the shared ceiling entirely.
        let (mut from, mut wider) = (self.id, self.parent());
        while let Some(limit) = wider {
            limit.charge(from, bytes, due).await;
            (from, wider) = (limit.id, limit.parent());
        }
    }

    /// This limiter's own accounting, ignoring any it sits inside.
    async fn charge(&self, account: u64, bytes: usize, due: i64) {
        self.passed.fetch_add(bytes as u64, Ordering::Relaxed);
        let rate = self.rate();
        if rate == 0 || bytes == 0 {
            return;
        }

        let (place, era, mut wait) = {
            let mut accounts = self.accounts();
            accounts.catch_up(rate as f64);
            if due < 0 {
                accounts.give_back(account, -due as f64);
                return;
            }
            let place = accounts.charge(account, due as f64);
            (place, accounts.era, accounts.wait(account, place, rate as f64))
        };
        if wait.is_some() {
            self.waits.fetch_add(1, Ordering::Relaxed);
        }
        while let Some(time) = wait {
            // Never long before looking again: somebody else may have
            // finished and left more for this one, or the limit changed.
            tokio::time::sleep(time.clamp(Duration::from_millis(1), LOOK_AGAIN)).await;
            let rate = self.rate();
            let mut accounts = self.accounts();
            if rate == 0 || accounts.era != era {
                return;
            }
            accounts.catch_up(rate as f64);
            wait = accounts.wait(account, place, rate as f64);
        }
    }
}

/// The longest a waiting reader goes without looking at how things stand.
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// As large as a chunk gets: what hyper reads at most in one go.
const LARGEST_CHUNK: usize = 400 * 1024;

/// One connection's reading through a limiter.
///
/// Keeps what it has paid ahead, and gives back what it did not use when it
/// is done.
#[derive(Debug)]
pub struct Reader {
    limiter: Option<Arc<RateLimiter>>,
    ahead: usize,
}

impl Reader {
    pub fn new(limiter: Option<Arc<RateLimiter>>) -> Self {
        Self { limiter, ahead: 0 }
    }

    /// Accounts for `bytes` just received and for the chunk to come, sleeping
    /// until the limit allows for both.
    pub async fn took(&mut self, bytes: usize) {
        let Some(limiter) = &self.limiter else { return };
        // Twice this one, because a chunk doubles while the line keeps up.
        let next = (2 * bytes).min(bytes.max(LARGEST_CHUNK));
        let due = (bytes + next) as i64 - self.ahead as i64;
        // Before the wait: it is charged from the moment the wait begins, and
        // a reader dropped in the middle of one has it to give back.
        self.ahead = next;
        limiter.pay(bytes, due).await;
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut limit = self.limiter.take();
        let mut account = limit.as_ref().map_or(0, |limit| limit.id);
        while let Some(this) = limit {
            if this.rate() > 0 {
                this.accounts().give_back(account, self.ahead as f64);
            }
            account = this.id;
            limit = this.parent();
        }
    }
}

/// Many small takers going through a limiter as one: a torrent's peers.
///
/// Each asks for sixteen kilobytes at a time. Paid for one by one, there is a
/// gap after every payment in which nothing is owed, and what is not owed
/// goes to the downloads beside it, which left a torrent four tenths of a
/// limit instead of half. So a larger amount is paid for and handed out.
#[derive(Debug)]
pub struct Purse {
    limiter: Arc<RateLimiter>,
    /// Paid for and not handed out. Waited for in turn, so no taker starves.
    ahead: tokio::sync::Mutex<usize>,
}

impl Purse {
    pub fn new(limiter: Arc<RateLimiter>) -> Self {
        Self { limiter, ahead: tokio::sync::Mutex::new(0) }
    }

    /// Returns once `bytes` more may be fetched.
    pub async fn take(&self, bytes: usize) {
        if self.limiter.tightest() == 0 {
            // Counted, and nothing to wait for.
            return self.limiter.take(bytes).await;
        }
        let mut ahead = self.ahead.lock().await;
        if *ahead < bytes {
            let eighth = usize::try_from(self.limiter.tightest() / 8).unwrap_or(usize::MAX);
            let amount = eighth.clamp(bytes, bytes.max(LARGEST_CHUNK));
            self.limiter.take(amount).await;
            *ahead += amount;
        }
        *ahead -= bytes;
    }
}

/// Reads a rate such as `5M`, `500K` or `1048576`, in bytes per second.
///
/// Binary multiples, as everywhere else in this program. Zero, `0` or
/// `off` means no limit.
pub fn parse_rate(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") {
        return Ok(0);
    }
    let lower = trimmed.to_ascii_lowercase();
    let body = lower.trim_end_matches("/s").trim_end_matches("b");
    let (digits, multiplier) = match body.chars().last() {
        Some('k') => (&body[..body.len() - 1], 1u64 << 10),
        Some('m') => (&body[..body.len() - 1], 1u64 << 20),
        Some('g') => (&body[..body.len() - 1], 1u64 << 30),
        _ => (body, 1),
    };
    let value: f64 =
        digits.trim().parse().map_err(|_| format!("{text} is not a rate; try 5M or 500K"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{text} is not a rate; try 5M or 500K"));
    }
    Ok((value * multiplier as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `total` bytes through in `chunk`-sized reads and reports how
    /// long it took, on a paused clock so the answer is exact.
    async fn time_to_pass(limiter: &RateLimiter, total: usize, chunk: usize) -> Duration {
        let started = Instant::now();
        let mut sent = 0;
        while sent < total {
            let piece = chunk.min(total - sent);
            limiter.take(piece).await;
            sent += piece;
        }
        started.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn it_says_when_it_is_holding_somebody_back() {
        // Held by the wider limit, asked of the narrower one: the download
        // knows only its own.
        let wide = Arc::new(RateLimiter::new(1024));
        let own = Arc::new(RateLimiter::within(0, wide));
        assert!(!own.is_holding());

        let reader = tokio::spawn({
            let own = Arc::clone(&own);
            async move { own.take(1 << 20).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(own.tightest(), 1024);
        assert!(own.is_holding(), "a megabyte at a kilobyte a second is a long sleep");

        reader.abort();
        let _ = reader.await;
        assert!(!own.is_holding(), "a cancelled reader is not being held");
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_that_changes_queue_answers_to_the_new_one() {
        let slow = Arc::new(RateLimiter::new(1 << 20));
        let quick = Arc::new(RateLimiter::new(4 << 20));
        let own = RateLimiter::within(0, slow);
        let before = time_to_pass(&own, 4 << 20, 16 << 10).await.as_secs_f64();
        own.move_within(quick);
        let after = time_to_pass(&own, 4 << 20, 16 << 10).await.as_secs_f64();
        assert!(before > 3.5 && after < 1.1, "{before:.2} s, then {after:.2} s");
    }

    #[tokio::test(start_paused = true)]
    async fn throughput_follows_the_limit() {
        // 4 MiB at 1 MiB/s should take about four seconds. Not exactly: the
        // first quarter-second burst is allowed, which is the point of it.
        let limiter = RateLimiter::new(1 << 20);
        let took = time_to_pass(&limiter, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((3.5..=4.1).contains(&seconds), "took {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn many_connections_do_not_start_ahead_of_the_limit() {
        // Sixteen connections whose chunks double as they find the line quick,
        // as they do. Each is given its chunk the moment it asks, so the only
        // thing holding them is the limit.
        let limiter = Arc::new(RateLimiter::new(500 << 10));
        let started = Instant::now();
        for _ in 0..16 {
            let mut reader = Reader::new(Some(Arc::clone(&limiter)));
            tokio::spawn(async move {
                let mut chunk = 8 << 10;
                loop {
                    reader.took(chunk).await;
                    chunk = (chunk * 2).min(400 << 10);
                }
            });
        }
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let allowed = started.elapsed().as_secs_f64() * f64::from(500 << 10);
            let over = limiter.passed() as f64 - allowed;
            assert!(over < f64::from(500 << 10), "{over} over after {:?}", started.elapsed());
        }
        let rate = limiter.passed() as f64 / started.elapsed().as_secs_f64();
        assert!(rate > 0.85 * f64::from(500 << 10), "and it is not held back either: {rate}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_with_one_connection_gets_as_much_as_one_with_sixteen() {
        // A video through yt-dlp beside an ordinary download: one reader of
        // small chunks against sixteen of large ones. It got nothing at all.
        let wide = Arc::new(RateLimiter::new(1_000_000));
        let video = Arc::new(RateLimiter::within(0, Arc::clone(&wide)));
        let file = Arc::new(RateLimiter::within(0, Arc::clone(&wide)));
        let read = |limiter: &Arc<RateLimiter>, chunk: usize| {
            let mut reader = Reader::new(Some(Arc::clone(limiter)));
            tokio::spawn(async move {
                loop {
                    reader.took(chunk).await;
                }
            })
        };
        let connections: Vec<_> = (0..16).map(|_| read(&file, 400 << 10)).collect();
        tokio::time::sleep(Duration::from_secs(10)).await;
        read(&video, 16 << 10);
        tokio::time::sleep(Duration::from_secs(20)).await;
        let share = video.passed() as f64 / 20e6;
        assert!((0.4..0.55).contains(&share), "the video had {share:.2} of the limit");

        // And all of it, once it is alone.
        connections.iter().for_each(tokio::task::JoinHandle::abort);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let before = video.passed();
        tokio::time::sleep(Duration::from_secs(10)).await;
        let share = (video.passed() - before) as f64 / 10e6;
        assert!((0.9..1.1).contains(&share), "alone, it had {share:.2}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_limit_reaches_whoever_is_already_waiting() {
        let limiter = Arc::new(RateLimiter::new(1024));
        let started = Instant::now();
        let waiting = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            async move { limiter.take(10 << 20).await }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        limiter.set_rate(0);
        waiting.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "it slept through the change");
    }

    #[tokio::test(start_paused = true)]
    async fn what_was_paid_ahead_is_given_back() {
        let wide = Arc::new(RateLimiter::new(1 << 20));
        let own = Arc::new(RateLimiter::within(1 << 20, Arc::clone(&wide)));
        for _ in 0..8 {
            Reader::new(Some(Arc::clone(&own))).took(256 << 10).await;
        }
        // Two megabytes, plus the wait for the last chunk that never came.
        let seconds = {
            let started = Instant::now();
            own.take(1).await;
            started.elapsed()
        };
        assert!(seconds < Duration::from_millis(10), "it was still owed: {seconds:?}");
        assert_eq!((own.passed(), wide.passed()), ((2 << 20) + 1, (2 << 20) + 1));
    }

    #[tokio::test(start_paused = true)]
    async fn no_limit_costs_nothing() {
        let limiter = RateLimiter::new(0);
        let took = time_to_pass(&limiter, 64 << 20, 16 << 10).await;
        assert_eq!(took, Duration::ZERO);
        assert_eq!(limiter.waits(), 0, "an unlimited reader should never wait");
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunk_larger_than_the_allowance_still_goes_through() {
        // The reason for charging first: a limit that waited until it held the whole
        // chunk would never release one bigger than its own capacity.
        let limiter = RateLimiter::new(64 << 10);
        let took = time_to_pass(&limiter, 1 << 20, 1 << 20).await;
        // One 1 MiB read at 64 KiB/s is sixteen seconds of debt.
        let seconds = took.as_secs_f64();
        assert!((15.0..=16.5).contains(&seconds), "took {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_spell_does_not_save_up_a_burst() {
        // Someone who sets a limit does not want a download that started
        // after a pause to run flat out for several seconds.
        let limiter = RateLimiter::new(1 << 20);
        tokio::time::sleep(Duration::from_secs(60)).await;
        limiter.take(0).await;

        let took = time_to_pass(&limiter, 2 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!(seconds >= 1.6, "a minute of idling bought too much: {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_rate_takes_effect_at_once() {
        let limiter = RateLimiter::new(1 << 20);
        limiter.set_rate(4 << 20);
        let took = time_to_pass(&limiter, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((0.8..=1.1).contains(&seconds), "took {seconds:.2}s");

        limiter.set_rate(0);
        let took = time_to_pass(&limiter, 64 << 20, 16 << 10).await;
        assert_eq!(took, Duration::ZERO, "switching the limit off should be immediate");
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_readers_share_one_limit() {
        // The reason it is global: four downloads under a 1 MiB/s limit
        // should between them take 1 MiB/s, not 4.
        let limiter = std::sync::Arc::new(RateLimiter::new(1 << 20));
        let started = Instant::now();

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let limiter = std::sync::Arc::clone(&limiter);
            tasks.push(tokio::spawn(async move {
                time_to_pass(&limiter, 1 << 20, 16 << 10).await;
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        let seconds = started.elapsed().as_secs_f64();
        assert!((3.5..=4.2).contains(&seconds), "4 MiB across four readers took {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_is_counted_so_a_throttled_measurement_can_be_discarded() {
        let limiter = RateLimiter::new(64 << 10);
        assert_eq!(limiter.waits(), 0);
        time_to_pass(&limiter, 1 << 20, 16 << 10).await;
        assert!(limiter.waits() > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_limit_cannot_escape_the_shared_one() {
        // The whole reason a job limit nests rather than replaces. Asking
        // for 8 MiB/s on one download while the ceiling is 1 MiB/s must
        // still give 1, or "limit everything to 1" would mean nothing.
        let shared = Arc::new(RateLimiter::new(1 << 20));
        let job = RateLimiter::within(8 << 20, Arc::clone(&shared));

        let took = time_to_pass(&job, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((3.5..=4.1).contains(&seconds), "took {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_job_limit_tighter_than_the_shared_one_is_the_one_that_bites() {
        let shared = Arc::new(RateLimiter::new(8 << 20));
        let job = RateLimiter::within(1 << 20, Arc::clone(&shared));

        let took = time_to_pass(&job, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((3.5..=4.1).contains(&seconds), "took {seconds:.2}s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_with_no_limit_of_its_own_still_answers_to_the_shared_one() {
        // Zero means "nothing extra", not "exempt". The early return in
        // `charge` makes this the easy thing to get wrong.
        let shared = Arc::new(RateLimiter::new(1 << 20));
        let job = RateLimiter::within(0, Arc::clone(&shared));

        let took = time_to_pass(&job, 2 << 20, 16 << 10).await;
        assert!(took.as_secs_f64() > 1.0, "took {took:?}, so it slipped the ceiling");
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_on_the_shared_limit_still_spoils_the_measurement() {
        // `waits` exists so a download can throw away a speed it measured
        // while being held back. Held back by the ceiling counts: the
        // number it measured describes the ceiling either way.
        let shared = Arc::new(RateLimiter::new(1 << 20));
        let job = RateLimiter::within(0, Arc::clone(&shared));

        time_to_pass(&job, 2 << 20, 16 << 10).await;
        assert_eq!(job.rate(), 0, "the job itself set no limit");
        assert!(job.waits() > 0, "the wait happened one level up and was not counted");
    }

    #[tokio::test(start_paused = true)]
    async fn a_queue_limit_is_shared_by_everything_in_it() {
        // Three levels, which is what the engine builds: download inside
        // queue inside shared. Two downloads from the same queue come to the
        // queue's limit between them, not to it each -- the whole difference
        // between a limit on a queue and the same number set on each of its
        // downloads.
        let shared = Arc::new(RateLimiter::new(0));
        let queue = Arc::new(RateLimiter::within(1 << 20, shared));
        let one = RateLimiter::within(0, Arc::clone(&queue));
        let two = RateLimiter::within(0, Arc::clone(&queue));

        // 2 MiB each, at the same time, through a shared 1 MiB/s: four
        // seconds for the pair however the bytes are divided up.
        let started = Instant::now();
        tokio::join!(time_to_pass(&one, 2 << 20, 16 << 10), time_to_pass(&two, 2 << 20, 16 << 10));
        let seconds = started.elapsed().as_secs_f64();
        assert!((3.5..=4.5).contains(&seconds), "took {seconds:.2}s for 4 MiB at 1 MiB/s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_cannot_outrun_its_queue_by_asking_for_more() {
        // The same argument as the shared ceiling, one level down: a queue
        // held to 1 MiB/s means nothing if a download in it can ask for 8.
        let shared = Arc::new(RateLimiter::new(0));
        let queue = Arc::new(RateLimiter::within(1 << 20, shared));
        let job = RateLimiter::within(8 << 20, queue);

        let took = time_to_pass(&job, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((3.5..=4.1).contains(&seconds), "took {seconds:.2}s");
    }

    #[test]
    fn rates_are_read_the_way_people_write_them() {
        assert_eq!(parse_rate("5M").unwrap(), 5 << 20);
        assert_eq!(parse_rate("500k").unwrap(), 500 << 10);
        assert_eq!(parse_rate("1.5MB/s").unwrap(), (1.5 * (1u64 << 20) as f64) as u64);
        assert_eq!(parse_rate("2G").unwrap(), 2 << 30);
        assert_eq!(parse_rate("1048576").unwrap(), 1 << 20);
        assert_eq!(parse_rate("off").unwrap(), 0);
        assert_eq!(parse_rate("0").unwrap(), 0);
        assert!(parse_rate("fast").is_err());
        assert!(parse_rate("-5M").is_err());
    }
}
