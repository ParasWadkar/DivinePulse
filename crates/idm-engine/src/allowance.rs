//! So much data in so much time, for a connection that is paid for by it.
//!
//! The arithmetic only, with the time handed in, as in [`crate::schedule`].
//! What it decides is put into effect in the same way as well: an allowance
//! that is used up is a stop window that ends when the next one begins.
//!
//! A period begins with the first byte after the last one ended, and not at a
//! fixed hour. Whoever wants "5 GB a day" wants to know that no day of theirs
//! has more than that in it, whenever they happened to start.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Allowance {
    /// When this period began, in seconds since 1970; zero before the first.
    pub began: u64,
    pub used: u64,
}

impl Allowance {
    /// Adds what has come in since the last look.
    ///
    /// Returns when downloads may go on, if they may not now.
    pub fn count(&mut self, bytes: u64, now: u64, limit: u64, hours: u32) -> Option<u64> {
        let length = u64::from(hours.max(1)) * 3600;
        // Before it began is a clock that was put back. Waiting for it to
        // come round again could be a wait of years.
        if self.began == 0 || now < self.began || now >= self.began.saturating_add(length) {
            *self = Self::default();
        }
        if bytes > 0 && self.began == 0 {
            self.began = now;
        }
        self.used = self.used.saturating_add(bytes);
        (limit > 0 && self.used >= limit).then(|| self.began + length)
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        let written = serde_json::to_vec(self).map(|json| std::fs::write(path, json));
        if let Ok(Err(error)) = written {
            tracing::warn!(%error, "could not record how much data was used");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 3600;

    #[test]
    fn it_stops_when_it_is_used_up_and_starts_again_with_the_next_period() {
        let mut allowance = Allowance::default();
        assert_eq!(allowance.count(0, START - 999, 100, 24), None);
        assert_eq!(allowance.count(60, START, 100, 24), None);
        assert_eq!(allowance.count(60, START + 10, 100, 24), Some(START + DAY));
        assert_eq!(allowance.count(0, START + DAY - 1, 100, 24), Some(START + DAY));
        assert_eq!(allowance.count(0, START + DAY, 100, 24), None);
        assert_eq!(allowance.used, 0);
        // And that one begins when something is next downloaded.
        assert_eq!(allowance.count(100, START + 3 * DAY, 100, 24), Some(START + 4 * DAY));
    }

    #[test]
    fn a_larger_allowance_lets_it_go_on() {
        let mut allowance = Allowance { began: START, used: 100 };
        assert!(allowance.count(0, START + 1, 100, 24).is_some());
        assert_eq!(allowance.count(0, START + 1, 200, 24), None);
        assert_eq!(allowance.count(0, START + 1, 0, 24), None, "none at all");
        assert_eq!(allowance.used, 100, "and what was used is not forgotten");
    }

    #[test]
    fn a_clock_put_back_does_not_stop_downloads_for_years() {
        let mut allowance = Allowance { began: START, used: 100 };
        assert_eq!(allowance.count(0, START - DAY, 100, 24), None);
    }

    #[test]
    fn it_is_still_known_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allowance.json");
        assert_eq!(Allowance::load(&path), Allowance::default());
        let used = Allowance { began: START, used: 7 };
        used.save(&path);
        assert_eq!(Allowance::load(&path), used);
    }
}
