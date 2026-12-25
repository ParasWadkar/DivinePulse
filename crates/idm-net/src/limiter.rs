//! A speed limit shared by every download.
//!
//! A token bucket that is allowed to go into debt. A reader takes as many
//! tokens as the chunk it just received, immediately, and if that leaves the
//! bucket negative it sleeps off the debt before reading again. Debt rather
//! than waiting for enough tokens first, because a chunk can be larger than
//! the bucket holds: a bucket that insists on having the whole amount before
//! handing any of it out would wait for ever on a chunk bigger than itself.
//!
//! The waiting happens between reads, which is what makes it a real limit
//! rather than a delay. While a reader sleeps it is not polling the
//! response, so hyper stops draining the socket, the TCP receive window
//! closes and the server slows itself down. Nothing is downloaded at full
//! speed and then held back; it simply is not fetched any faster.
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

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;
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

pub struct RateLimiter {
    /// Bytes per second; zero means no limit.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
    /// How many reads have had to wait.
    ///
    /// Not for display. A download measures how fast a host can go, and
    /// remembers the answer for next time; if the limit held anything back
    /// while it was measuring, that answer describes the limit rather than
    /// the host, and must not be kept.
    waits: AtomicU64,
    /// How many readers are sleeping off their debt at this moment.
    holding: AtomicU32,
    /// A wider limit this one sits inside, charged for the same bytes.
    parent: Option<Arc<RateLimiter>>,
}

struct Bucket {
    tokens: f64,
    last: Instant,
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
            bucket: Mutex::new(Bucket { tokens: 0.0, last: Instant::now() }),
            waits: AtomicU64::new(0),
            holding: AtomicU32::new(0),
            parent: None,
        }
    }

    /// A limiter at `bytes_per_sec` that also answers to a wider one.
    ///
    /// For a limit on a single download. Every byte is charged to both, so
    /// this can only ever slow that download further -- it cannot buy it
    /// more than the shared ceiling allows. Zero means this one adds no
    /// limit of its own and only the wider one applies.
    pub fn within(bytes_per_sec: u64, parent: Arc<RateLimiter>) -> Self {
        Self { parent: Some(parent), ..Self::new(bytes_per_sec) }
    }

    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    /// Counting the wider limits too, because a download held up by the
    /// shared ceiling measured the ceiling just as surely as one held up by
    /// its own limit, and the measurement is equally not worth keeping.
    pub fn waits(&self) -> u64 {
        let mine = self.waits.load(Ordering::Relaxed);
        mine + self.parent.as_ref().map_or(0, |parent| parent.waits())
    }

    /// Whether something reading through this limiter is being held back now,
    /// by this limit or by a wider one it sits inside.
    ///
    /// For telling a download that is quiet because it was told to be from
    /// one whose server has gone away.
    pub fn is_holding(&self) -> bool {
        self.holding.load(Ordering::Relaxed) > 0
    }

    /// Changes the limit, taking effect from the next read.
    ///
    /// The bucket is emptied, so raising a limit cannot release a burst of
    /// allowance saved up under the old one, and lowering it takes hold at
    /// once rather than after the old allowance is spent.
    pub async fn set_rate(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
        let mut bucket = self.bucket.lock().await;
        bucket.tokens = 0.0;
        bucket.last = Instant::now();
    }

    /// Accounts for `bytes` just received, sleeping if they were too many.
    ///
    /// Free when there is no limit: the rate is checked before the lock, so
    /// an unlimited download never contends for it.
    pub async fn take(&self, bytes: usize) {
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

        self.charge(bytes).await;
        // Then every wider limit this one sits inside. Charged even when
        // this limiter is unlimited, or a download with no limit of its own
        // would slip the shared ceiling entirely.
        let mut wider = self.parent.as_deref();
        while let Some(limit) = wider {
            limit.charge(bytes).await;
            wider = limit.parent.as_deref();
        }
    }

    /// This limiter's own accounting, ignoring any it sits inside.
    async fn charge(&self, bytes: usize) {
        let rate = self.rate();
        if rate == 0 || bytes == 0 {
            return;
        }

        let wait = {
            let mut bucket = self.bucket.lock().await;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
            bucket.last = now;

            let rate = rate as f64;
            let ceiling = (rate * BURST.as_secs_f64()).max(MIN_BURST_BYTES);
            bucket.tokens = (bucket.tokens + elapsed * rate).min(ceiling);
            bucket.tokens -= bytes as f64;

            (bucket.tokens < 0.0).then(|| Duration::from_secs_f64(-bucket.tokens / rate))
        };

        if let Some(wait) = wait {
            self.waits.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(wait).await;
        }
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
        assert!(own.is_holding(), "a megabyte at a kilobyte a second is a long sleep");

        reader.abort();
        let _ = reader.await;
        assert!(!own.is_holding(), "a cancelled reader is not being held");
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
    async fn no_limit_costs_nothing() {
        let limiter = RateLimiter::new(0);
        let took = time_to_pass(&limiter, 64 << 20, 16 << 10).await;
        assert_eq!(took, Duration::ZERO);
        assert_eq!(limiter.waits(), 0, "an unlimited reader should never wait");
    }

    #[tokio::test(start_paused = true)]
    async fn a_chunk_larger_than_the_bucket_still_goes_through() {
        // The reason for debt: a bucket that waited until it held the whole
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
        limiter.set_rate(4 << 20).await;
        let took = time_to_pass(&limiter, 4 << 20, 16 << 10).await;
        let seconds = took.as_secs_f64();
        assert!((0.8..=1.1).contains(&seconds), "took {seconds:.2}s");

        limiter.set_rate(0).await;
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
