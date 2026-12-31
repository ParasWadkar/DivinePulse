//! How far along everything is, on the taskbar button.
//!
//! The one place it can be read without opening the window, and the whole of
//! what is on screen when it is minimised.

use std::collections::HashSet;

use serde_json::Value;
use tauri::window::{ProgressBarState, ProgressBarStatus};

/// What the button should be showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    Nothing,
    /// Something is arriving, and it is this many per cent of the way there.
    Filling(u64),
    /// Something is arriving and nobody knows how much of it there is.
    Unknown,
    /// Everything left is stopped, by somebody or by the network.
    Held(u64),
    /// Something failed since the window was last looked at.
    Failed,
}

/// Works it out from the downloads as a snapshot carries them.
///
/// `noticed` is the failures somebody has already had the window open for.
/// Without it one failure would leave the button red for the rest of the
/// day, long after it was read.
fn shown(jobs: &[Value], noticed: &HashSet<u64>) -> Shown {
    let in_state = |wanted: &'static str| jobs.iter().filter(move |job| job["state"] == wanted);

    // Of the ones with a size. One without would otherwise hold the figure
    // down or be left to guess at.
    let share = |jobs: &mut dyn Iterator<Item = &Value>| {
        let (mut got, mut all) = (0u128, 0u128);
        for job in jobs {
            if let Some(total) = job["total"].as_u64().filter(|total| *total > 0) {
                got += u128::from(job["downloaded"].as_u64().unwrap_or(0).min(total));
                all += u128::from(total);
            }
        }
        (all > 0).then(|| (got * 100 / all) as u64)
    };

    if in_state("running").next().is_some() {
        return share(&mut in_state("running")).map_or(Shown::Unknown, Shown::Filling);
    }
    if jobs.iter().any(|job| {
        job["state"] == "failed" && job["id"].as_u64().is_some_and(|id| !noticed.contains(&id))
    }) {
        return Shown::Failed;
    }
    // One that is here already is waiting for a word, not part way through.
    let paused = in_state("paused").filter(|job| job["already"].is_null());
    let mut held = paused.chain(in_state("reconnecting")).peekable();
    if held.peek().is_some() {
        return Shown::Held(share(&mut held).unwrap_or(0));
    }
    Shown::Nothing
}

/// The button, and what it was last told.
#[derive(Default)]
pub struct Bar {
    last: Option<Shown>,
    noticed: HashSet<u64>,
}

impl Bar {
    pub fn show(&mut self, window: &tauri::WebviewWindow, jobs: &[Value]) {
        if window.is_focused().unwrap_or(false) {
            self.noticed = jobs
                .iter()
                .filter(|job| job["state"] == "failed")
                .filter_map(|job| job["id"].as_u64())
                .collect();
        }
        let now = shown(jobs, &self.noticed);
        // Only on a change: this is asked twice a second, and each call is a
        // message to the shell.
        if self.last == Some(now) {
            return;
        }
        let (status, progress) = match now {
            Shown::Nothing => (ProgressBarStatus::None, None),
            Shown::Filling(percent) => (ProgressBarStatus::Normal, Some(percent)),
            Shown::Unknown => (ProgressBarStatus::Indeterminate, None),
            Shown::Held(percent) => (ProgressBarStatus::Paused, Some(percent)),
            Shown::Failed => (ProgressBarStatus::Error, Some(100)),
        };
        match window.set_progress_bar(ProgressBarState { status: Some(status), progress }) {
            Ok(()) => self.last = Some(now),
            Err(error) => tracing::debug!(%error, "could not update the taskbar button"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seen(jobs: &[Value]) -> Shown {
        shown(jobs, &HashSet::new())
    }

    #[test]
    fn it_is_the_share_of_everything_running_with_a_size() {
        let jobs = [
            json!({"id": 1, "state": "running", "downloaded": 50, "total": 100}),
            json!({"id": 2, "state": "running", "downloaded": 0, "total": 300}),
            json!({"id": 3, "state": "running", "downloaded": 9_999}),
            json!({"id": 4, "state": "queued", "downloaded": 0, "total": 5_000}),
        ];
        assert_eq!(seen(&jobs), Shown::Filling(12));
        assert_eq!(seen(&jobs[2..3]), Shown::Unknown, "no size at all is not zero per cent");
    }

    #[test]
    fn stopped_downloads_hold_it_and_finished_ones_clear_it() {
        let paused = json!({"id": 1, "state": "paused", "downloaded": 30, "total": 100});
        let done = json!({"id": 2, "state": "completed", "downloaded": 100, "total": 100});
        assert_eq!(seen(&[paused, done.clone()]), Shown::Held(30));
        assert_eq!(seen(&[done]), Shown::Nothing);
        assert_eq!(seen(&[]), Shown::Nothing);
    }

    #[test]
    fn a_failure_shows_until_it_has_been_seen_and_never_over_a_running_one() {
        let failed = json!({"id": 7, "state": "failed", "downloaded": 1, "total": 2});
        let running = json!({"id": 8, "state": "running", "downloaded": 1, "total": 4});
        assert_eq!(seen(std::slice::from_ref(&failed)), Shown::Failed);
        assert_eq!(shown(std::slice::from_ref(&failed), &HashSet::from([7])), Shown::Nothing);
        assert_eq!(seen(&[failed, running]), Shown::Filling(25));
    }
}
