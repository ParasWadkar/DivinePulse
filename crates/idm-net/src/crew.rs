//! The connections at work on a download, and which bytes each answers for.
//!
//! Work moves between connections while they are running: a slow one has its
//! tail taken, the last piece of a file is raced on two at once, a silent one
//! is dropped. Each of those changes who must hand unfinished bytes back when
//! a connection ends, and getting it wrong is quiet either way. Handed back by
//! nobody, the download waits for ever on bytes no one is fetching; handed
//! back by two, they are fetched twice and the file is right but late. So the
//! rule is kept in one place: **every unfinished byte has exactly one owner.**

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use idm_core::ByteRange;
use idm_core::sched::{ClaimId, ClaimSnapshot, LiveClaim, QuietClock, WorkLedger};
use tokio::sync::Notify;

/// One connection, and the claim it is working through.
pub(crate) struct Worker {
    pub claim: Arc<LiveClaim>,
    /// Told when nobody wants the rest of this, so that a connection waiting
    /// on a server that will never speak again stops waiting.
    pub cut: Arc<Notify>,
    issued: Instant,
    /// The bytes this one hands back if it stops short. Empty for a racer:
    /// they belong to the connection it is racing.
    owns: ByteRange,
    /// The claim this one is a second copy of.
    races: Option<ClaimId>,
    quiet: QuietClock,
    quiet_ms: u64,
}

impl Worker {
    /// Over the whole life of the claim, the wait for its first byte included,
    /// and nothing at all once it has gone quiet: an average of better times
    /// would have a stopped connection look like a moving one for as long as
    /// the download took to finish without it.
    fn rate_bps(&self, stopped_after_ms: u64) -> f64 {
        if self.quiet_ms >= stopped_after_ms {
            return 0.0;
        }
        let moved = self.claim.cursor().saturating_sub(self.claim.start());
        let secs = self.issued.elapsed().as_secs_f64();
        if secs <= 0.001 { 0.0 } else { moved as f64 / secs }
    }
}

/// A finished connection's part of the story.
pub(crate) struct Retired {
    pub moved: u64,
    pub secs: f64,
}

#[derive(Default)]
pub(crate) struct Crew {
    workers: HashMap<ClaimId, Worker>,
}

impl Crew {
    pub fn len(&self) -> usize {
        self.workers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.workers.is_empty()
    }

    pub fn claims(&self) -> impl Iterator<Item = &Arc<LiveClaim>> {
        self.workers.values().map(|worker| &worker.claim)
    }

    /// How many the server has sent something to.
    pub fn answered(&self) -> usize {
        self.claims().filter(|claim| claim.heard() > 0).count()
    }

    /// Puts a connection to work on `claim`, which the ledger already holds.
    pub fn hire(&mut self, claim: Arc<LiveClaim>, races: Option<ClaimId>, now_ms: u64) -> &Worker {
        let owns = match races {
            None => claim.range(),
            Some(_) => ByteRange::empty_at(claim.start()),
        };
        let worker = Worker {
            cut: Arc::new(Notify::new()),
            issued: Instant::now(),
            owns,
            races,
            quiet: QuietClock::new(now_ms),
            quiet_ms: 0,
            claim,
        };
        self.workers.entry(worker.claim.id()).insert_entry(worker).into_mut()
    }

    pub fn snapshots(&self, stopped_after_ms: u64, now_ms: u64) -> Vec<ClaimSnapshot> {
        self.workers
            .values()
            .map(|worker| worker.claim.snapshot(worker.rate_bps(stopped_after_ms), now_ms))
            .collect()
    }

    /// Whether this claim is one side of a race already.
    pub fn in_a_race(&self, id: ClaimId) -> bool {
        self.workers.get(&id).is_some_and(|worker| worker.races.is_some())
            || self.workers.values().any(|worker| worker.races == Some(id))
    }

    /// Ends races that both sides are losing, so they can be run again.
    ///
    /// A second connection to the same server is no less likely than the
    /// first to be a slow one. The one further behind goes, and the other is
    /// then a claim like any other, to be split or raced afresh.
    ///
    /// Not before the second has had an answer. A server slow to give one is
    /// slow to give the next as well, and would be asked over and over.
    pub fn end_hopeless_races(&self, hopeless: impl Fn(ClaimId) -> bool) {
        for (id, racer) in &self.workers {
            let Some(rival) = racer.races.and_then(|rival| self.workers.get(&rival)) else {
                continue;
            };
            if racer.claim.heard() > 0 && hopeless(*id) && hopeless(rival.claim.id()) {
                let behind =
                    if racer.claim.cursor() > rival.claim.cursor() { rival } else { racer };
                behind.cut.notify_one();
            }
        }
    }

    /// Takes everything from `at` onwards away from `donor`, for whoever asked.
    ///
    /// Not from either side of a race: two connections are at those bytes
    /// already, and only one of them owns any to give.
    pub fn take_tail(&mut self, donor: ClaimId, at: u64, now_ms: u64) -> Option<ByteRange> {
        if self.in_a_race(donor) {
            return None;
        }
        let worker = self.workers.get_mut(&donor)?;
        let taken = worker.claim.try_steal_at(at, now_ms)?;
        // Or the donor hands back, when it finishes, bytes that are by then
        // somebody else's, and they are given out a second time.
        worker.owns = worker.owns.with_end(at);
        Some(taken)
    }

    /// Asks a connection to stop where it is. It keeps what it owns until it
    /// has, so that nothing is given out while it may still be arriving.
    pub fn stop_at_next_piece(&self, id: ClaimId, now_ms: u64) -> bool {
        self.workers.get(&id).is_some_and(|worker| {
            worker.claim.try_steal_at(worker.claim.cursor(), now_ms).is_some()
        })
    }

    /// Settles up after a connection that got as far as `reached`.
    pub fn retire(
        &mut self,
        id: ClaimId,
        reached: u64,
        now_ms: u64,
        ledger: &mut WorkLedger,
    ) -> Option<Retired> {
        let worker = self.workers.remove(&id)?;
        let racer = self.workers.values_mut().find(|other| other.races == Some(id));

        if let Some(rival) = worker.races {
            // A racer that got there has done the rest of the other's work,
            // whatever became of its own. One that did not changes nothing.
            if reached >= worker.claim.end_hard()
                && let Some(rival) = self.workers.get_mut(&rival)
            {
                let from = worker.claim.start();
                rival.owns = rival.owns.with_end(from.max(rival.owns.start()));
                // Raced for only its tail, it still has the front to finish.
                if rival.claim.cursor() >= from {
                    rival.cut.notify_one();
                } else {
                    rival.claim.try_steal_at(from, now_ms);
                }
            }
        } else if reached >= worker.owns.end() {
            if let Some(racer) = racer {
                racer.races = None;
                racer.cut.notify_one();
            }
        } else if let Some(racer) = racer {
            // The race is over because one side gave up. The other goes on
            // alone, and now answers for the bytes.
            let from = racer.claim.start();
            racer.races = None;
            racer.owns = ByteRange::new(from, worker.owns.end());
            if reached < from {
                ledger.release(ByteRange::new(reached.max(worker.owns.start()), from));
            }
        } else {
            ledger.release(worker.owns.with_start(reached.max(worker.owns.start())));
        }

        Some(Retired {
            moved: worker.claim.cursor().saturating_sub(worker.claim.start()),
            secs: worker.issued.elapsed().as_secs_f64(),
        })
    }

    /// Drops connections whose server has said nothing for too long.
    ///
    /// Returns how many, and how many of those never got a byte of the file.
    pub fn drop_the_silent(&mut self, now_ms: u64, gave_up_waiting: u32) -> (u64, u32) {
        for worker in self.workers.values_mut() {
            worker.quiet_ms = worker.quiet.look(&worker.claim, now_ms);
        }
        let moving =
            self.workers.values().any(|w| w.claim.heard() > 0 && w.quiet_ms < STILL_MOVING_MS);
        let (mut dropped, mut unanswered) = (0, 0);
        for worker in self.workers.values_mut() {
            let answered = worker.claim.heard() > 0;
            if worker.quiet_ms >= idm_core::sched::patience_ms(answered, moving, gave_up_waiting) {
                tracing::debug!(id = %worker.claim.id(), quiet_ms = worker.quiet_ms, "gone silent");
                worker.cut.notify_one();
                // It takes a moment to go. Not to be counted again meanwhile.
                worker.quiet = QuietClock::new(now_ms);
                dropped += 1;
                unanswered += u32::from(!answered);
            }
        }
        (dropped, unanswered)
    }
}

/// Heard from this recently counts as moving.
const STILL_MOVING_MS: u64 = 1_000;

#[cfg(test)]
mod tests {
    use super::*;
    use idm_core::sched::Protocol;

    const MIB: u64 = 1 << 20;

    struct Bench {
        crew: Crew,
        ledger: WorkLedger,
        next: u32,
    }

    impl Bench {
        fn new() -> Self {
            Self { crew: Crew::default(), ledger: WorkLedger::new(16 * MIB), next: 0 }
        }

        /// A worker on `start..end` MiB that has got as far as `at` MiB.
        fn hire(&mut self, start: u64, end: u64, at: u64, races: Option<ClaimId>) -> ClaimId {
            self.next += 1;
            let id = ClaimId(self.next);
            let range = ByteRange::new(start * MIB, end * MIB);
            if races.is_none() {
                self.ledger.reserve(range);
            }
            let claim = Arc::new(LiveClaim::new(id, range, Protocol::Http1, 0));
            self.crew.hire(Arc::clone(&claim), races, 0);
            self.advance(id, at - start);
            id
        }

        fn advance(&mut self, id: ClaimId, mib: u64) {
            let claim = self.crew.claims().find(|claim| claim.id() == id).unwrap();
            claim.advance(mib * MIB);
        }

        fn retire(&mut self, id: ClaimId) {
            let reached = self.crew.claims().find(|c| c.id() == id).unwrap().cursor();
            self.crew.retire(id, reached, 0, &mut self.ledger);
        }

        /// What has been handed back, in MiB, and is free to give out.
        fn free(&self) -> u64 {
            self.ledger.unassigned_bytes() / MIB
        }

        fn told_to_stop(&self, id: ClaimId) -> bool {
            use std::future::Future;
            let cut = Arc::clone(&self.crew.workers[&id].cut);
            let mut told = std::pin::pin!(cut.notified());
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            told.as_mut().poll(&mut context).is_ready()
        }
    }

    #[test]
    fn a_connection_that_stops_short_hands_back_the_rest() {
        let mut bench = Bench::new();
        let id = bench.hire(0, 16, 5, None);
        assert_eq!(bench.free(), 0);
        bench.retire(id);
        assert_eq!(bench.free(), 11);
    }

    #[test]
    fn a_donor_does_not_hand_back_what_was_taken_from_it() {
        // It did, and nothing noticed, because nothing had ever been taken
        // from anybody: the thief's half was given out again to a third.
        let mut bench = Bench::new();
        let donor = bench.hire(0, 16, 2, None);
        let taken = bench.crew.take_tail(donor, 6 * MIB, 0).unwrap();
        assert_eq!(taken, ByteRange::new(6 * MIB, 16 * MIB));
        let thief = bench.hire(6, 16, 7, None);

        bench.retire(donor);
        assert_eq!(bench.free(), 4, "only its own unfinished part");
        bench.retire(thief);
        assert_eq!(bench.free(), 13);
    }

    #[test]
    fn whoever_finishes_a_race_first_ends_it() {
        // The second copy wins: the first is told to stop, though its server
        // may never say another word, and has nothing left to hand back.
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 14, None);
        let racer = bench.hire(14, 16, 14, Some(slow));
        assert!(bench.crew.in_a_race(slow) && bench.crew.in_a_race(racer));
        bench.advance(racer, 2);
        bench.retire(racer);
        assert!(bench.told_to_stop(slow));
        bench.retire(slow);
        assert_eq!(bench.free(), 0);

        // The first copy wins after all.
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 14, None);
        let racer = bench.hire(14, 16, 15, Some(slow));
        bench.advance(slow, 2);
        bench.retire(slow);
        assert!(bench.told_to_stop(racer));
        bench.retire(racer);
        assert_eq!(bench.free(), 0);
    }

    #[test]
    fn a_connection_raced_for_its_tail_keeps_the_front() {
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 8, None);
        let racer = bench.hire(12, 16, 16, Some(slow));
        bench.retire(racer);
        assert!(!bench.told_to_stop(slow));
        assert_eq!(bench.crew.workers[&slow].claim.end_soft(), 12 * MIB);
        bench.retire(slow);
        assert_eq!(bench.free(), 4);

        // And if it goes first, only the front is anybody else's to do.
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 8, None);
        let _racer = bench.hire(12, 16, 13, Some(slow));
        bench.retire(slow);
        assert_eq!(bench.free(), 4);
    }

    #[test]
    fn when_one_side_of_a_race_gives_up_the_other_carries_on() {
        // The racer dies: the first still owns everything, and can be raced
        // again.
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 12, None);
        let racer = bench.hire(12, 16, 13, Some(slow));
        bench.retire(racer);
        assert_eq!(bench.free(), 0);
        assert!(!bench.crew.in_a_race(slow));
        bench.retire(slow);
        assert_eq!(bench.free(), 4);

        // The first dies: its bytes are not given to a third connection while
        // the second is fetching them, and are if that one dies too.
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 12, None);
        let racer = bench.hire(12, 16, 13, Some(slow));
        bench.retire(slow);
        assert_eq!(bench.free(), 0);
        assert!(!bench.told_to_stop(racer));
        bench.retire(racer);
        assert_eq!(bench.free(), 3);
    }

    #[test]
    fn nothing_is_taken_from_either_side_of_a_race() {
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 4, None);
        let racer = bench.hire(8, 16, 9, Some(slow));
        assert_eq!(bench.crew.take_tail(slow, 6 * MIB, 0), None);
        assert_eq!(bench.crew.take_tail(racer, 12 * MIB, 0), None);
        bench.retire(racer);
        assert!(bench.crew.take_tail(slow, 6 * MIB, 0).is_some());
    }

    #[test]
    fn a_race_between_two_slow_ones_is_called_off() {
        let mut bench = Bench::new();
        let slow = bench.hire(0, 16, 14, None);
        let racer = bench.hire(14, 16, 15, Some(slow));
        bench.crew.end_hopeless_races(|id| id == slow);
        assert!(!bench.told_to_stop(slow), "the other one is doing fine");

        bench.crew.end_hopeless_races(|_| true);
        assert!(!bench.told_to_stop(slow), "the other one has not been answered yet");

        bench.crew.workers[&racer].claim.hear();
        bench.crew.end_hopeless_races(|_| true);
        assert!(bench.told_to_stop(slow), "the one behind goes");
        assert!(!bench.told_to_stop(racer));
        bench.retire(slow);
        assert!(!bench.crew.in_a_race(racer));
        bench.retire(racer);
        assert_eq!(bench.free(), 1, "and what is left has one owner");
    }

    #[test]
    fn only_the_silent_one_is_dropped() {
        let mut bench = Bench::new();
        let [dead, busy, new] = [(0, 4), (4, 8), (8, 12)].map(|(a, b)| bench.hire(a, b, a, None));
        let claim = |bench: &Bench, id: ClaimId| Arc::clone(&bench.crew.workers[&id].claim);
        for id in [dead, busy] {
            claim(&bench, id).hear();
            claim(&bench, id).listen();
        }
        for now in (0..3_000).step_by(150) {
            claim(&bench, busy).hear();
            assert_eq!(bench.crew.drop_the_silent(now, 0), (0, 0), "at {now} ms");
        }
        claim(&bench, busy).hear();
        assert_eq!(bench.crew.drop_the_silent(3_000, 0), (1, 0));
        assert!(bench.told_to_stop(dead));
        assert!(!bench.told_to_stop(busy) && !bench.told_to_stop(new));
        // It has not gone yet, and is not dropped twice.
        claim(&bench, busy).hear();
        assert_eq!(bench.crew.drop_the_silent(3_150, 0), (0, 0));
    }

    #[test]
    fn a_line_that_has_stopped_altogether_is_waited_for() {
        let mut bench = Bench::new();
        for (a, b) in [(0, 8), (8, 16)] {
            let id = bench.hire(a, b, a, None);
            bench.crew.workers[&id].claim.hear();
            bench.crew.workers[&id].claim.listen();
        }
        assert_eq!(bench.crew.drop_the_silent(0, 0), (0, 0));
        assert_eq!(bench.crew.drop_the_silent(5_000, 0), (0, 0), "a hiccup, not a death");
        assert_eq!(bench.crew.drop_the_silent(10_000, 0), (2, 0), "but not for ever");
    }
}
