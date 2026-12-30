//! Reading the line: is it full, and is anyone on it dead?
//!
//! Two questions the scheduler keeps having to answer, both from the same
//! evidence -- what has arrived lately -- and both easy to answer wrongly by
//! looking at one connection on its own. A connection that is slow because the
//! others are fast is not a problem, and a connection that has gone quiet
//! because everything has is not one either.
//!
//! Plain milliseconds rather than `Instant`, like the rest of this module, so
//! all of it can be tested without waiting.

use std::collections::VecDeque;

use super::LiveClaim;

/// Windows averaged into "lately". Three of them at the connection tick's
/// 150 ms is long enough to see past one late packet and short enough to
/// notice the end of a download, which is over in a second.
const WINDOWS: usize = 3;

/// Below this fraction of its best, the line has room to spare.
const SPARE_BELOW: f64 = 0.7;

/// A single window this far down says so without waiting for the average.
const PLAINLY_SPARE_BELOW: f64 = 0.35;

/// What the best is worth after each window. A line that has genuinely become
/// slower stops looking idle within a few seconds, while the last second of a
/// download is still judged against the speed it was reached at.
const PEAK_KEPT: f64 = 0.98;

/// Whether the line is being used to the full.
///
/// This is what decides if moving work between connections can help at all. On
/// a server that shares one allowance between them the total stays where it is
/// however the work is dealt out, so cutting one connection short to feed
/// another only throws away what was already on its way. Raced without this
/// test, a 64 MiB file from such a server cost 23% more data and 22% more
/// time. When the total has *dropped*, the missing speed belonged to
/// connections that finished, and there is something to be had by putting them
/// back to work.
#[derive(Debug, Clone, Default)]
pub struct LineMeter {
    recent: VecDeque<f64>,
    peak_bps: f64,
}

impl LineMeter {
    /// Records how much arrived in one window, over every connection.
    pub fn record(&mut self, aggregate_bps: f64) {
        self.recent.push_back(aggregate_bps);
        if self.recent.len() > WINDOWS {
            self.recent.pop_front();
        }
        self.peak_bps *= PEAK_KEPT;
        // Only a full set of windows can set the mark: one burst out of a
        // server's buffer is not a speed the line can keep.
        if self.recent.len() == WINDOWS {
            self.peak_bps = self.peak_bps.max(self.mean());
        }
    }

    fn mean(&self) -> f64 {
        self.recent.iter().sum::<f64>() / self.recent.len().max(1) as f64
    }

    /// Whether the line is carrying clearly less than it has shown it can.
    pub fn has_spare(&self) -> bool {
        let Some(last) = self.recent.back() else { return false };
        self.mean() < SPARE_BELOW * self.peak_bps || *last < PLAINLY_SPARE_BELOW * self.peak_bps
    }
}

/// How long a connection that has been sending may say nothing.
///
/// Three seconds is Surge's figure and was the best of the seven raced. The
/// cost of being wrong is one new connection, because what arrived is kept and
/// only the rest is asked for again.
const MID_BODY_MS: u64 = 3_000;

/// How long a server may take to send the first of what it was asked for.
///
/// Longer, because this one can be honest: a CDN fetching the middle of a large
/// file from its origin says nothing until it has it.
const FIRST_BYTE_MS: u64 = 10_000;

/// When nobody is being sent anything, it is the line and not a connection.
/// Hanging up on all of them would not bring it back any sooner, but a router
/// that forgot every connection at once never will, so there is an end to it.
const EVERYONE_MS: u64 = 10_000;

/// The first-byte wait doubles each time it runs out, up to here. A server
/// that needs twenty seconds would otherwise be hung up on at ten, every time.
const LONGEST_MS: u64 = 120_000;

/// How long a silence is too long.
///
/// `gave_up_waiting` is how many requests in this download have already been
/// dropped without a byte of the file arriving.
pub fn patience_ms(answered: bool, others_moving: bool, gave_up_waiting: u32) -> u64 {
    if !answered {
        return (FIRST_BYTE_MS << gave_up_waiting.min(8)).min(LONGEST_MS);
    }
    if others_moving { MID_BODY_MS } else { EVERYONE_MS }
}

/// Times one connection's silences.
#[derive(Debug, Clone, Copy)]
pub struct QuietClock {
    heard: u64,
    since_ms: u64,
}

impl QuietClock {
    pub fn new(now_ms: u64) -> Self {
        Self { heard: 0, since_ms: now_ms }
    }

    /// Looks at the claim, and says how long the server has kept it waiting.
    ///
    /// Time spent on anything else, such as a turn under the speed limit, does
    /// not count and starts the clock again.
    pub fn look(&mut self, claim: &LiveClaim, now_ms: u64) -> u64 {
        let heard = claim.heard();
        if heard != self.heard || !claim.is_listening() {
            self.heard = heard;
            self.since_ms = now_ms;
        }
        now_ms.saturating_sub(self.since_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extent::ByteRange;
    use crate::sched::{ClaimId, Protocol};

    fn meter(windows: &[f64]) -> LineMeter {
        let mut meter = LineMeter::default();
        windows.iter().for_each(|&bps| meter.record(bps));
        meter
    }

    #[test]
    fn a_line_at_its_usual_speed_has_nothing_to_spare() {
        assert!(!meter(&[]).has_spare());
        assert!(!meter(&[60.0]).has_spare(), "one window is not a speed to compare with");
        // A shared allowance as it actually measures: up and down, never off.
        assert!(!meter(&[16.0, 17.8, 14.0, 18.5, 13.7, 16.4, 15.1]).has_spare());
    }

    #[test]
    fn a_line_whose_connections_have_finished_has_plenty() {
        assert!(meter(&[60.0, 62.0, 61.0, 20.0, 15.0]).has_spare());
        assert!(meter(&[60.0, 62.0, 61.0, 6.0]).has_spare(), "plain from the first window");
    }

    #[test]
    fn a_line_that_became_slower_is_not_called_idle_for_ever() {
        let mut meter = meter(&[60.0; 3]);
        (0..5).for_each(|_| meter.record(36.0));
        assert!(meter.has_spare());
        (0..40).for_each(|_| meter.record(36.0));
        assert!(!meter.has_spare(), "six seconds at the new speed makes it the speed");
    }

    #[test]
    fn one_connection_is_given_less_time_than_the_whole_line() {
        assert!(patience_ms(true, true, 0) < patience_ms(true, false, 0));
        // Dropping connections never makes this shorter or longer: each one
        // that had been sending leaves the file further on than it was.
        assert_eq!(patience_ms(true, true, 0), patience_ms(true, true, 9));
    }

    #[test]
    fn a_server_slow_to_begin_is_given_longer_each_time() {
        // Without this, one that needs 15 seconds is never heard from at all.
        let waits: Vec<u64> = (0..40).map(|n| patience_ms(false, true, n)).collect();
        assert!(waits[0] < 15_000 && waits[1] > 15_000);
        assert!(waits.is_sorted());
        assert_eq!(*waits.last().unwrap(), LONGEST_MS);
    }

    #[test]
    fn only_waiting_for_the_server_counts_as_silence() {
        let claim = LiveClaim::new(ClaimId(1), ByteRange::new(0, 1 << 20), Protocol::Http1, 0);
        let mut clock = QuietClock::new(0);
        assert_eq!(clock.look(&claim, 400), 400, "the wait for an answer counts");

        // Bytes arrive, and the fetcher goes off to wait its turn under a
        // speed limit. However long that takes, the server is not at fault.
        claim.hear();
        assert_eq!(clock.look(&claim, 500), 0);
        assert_eq!(clock.look(&claim, 60_000), 0);

        claim.listen();
        assert_eq!(clock.look(&claim, 62_000), 2_000);
        // Something came and went between two looks.
        claim.hear();
        claim.listen();
        assert_eq!(clock.look(&claim, 63_000), 0);
    }
}
