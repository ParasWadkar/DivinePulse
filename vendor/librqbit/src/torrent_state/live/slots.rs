//! DivinePulse: who is sent to.
//!
//! It used to be everybody at once. What a line can send was cut into a slice
//! for each, and peers that are still fetching themselves give most to whoever
//! gives them most: a fiftieth of a line buys nothing from any of them. So a few
//! are sent to properly, the ones that send the most here, and one more by turns,
//! because that is how somebody better is found and how a newcomer gets started.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use peer_binary_protocol::Message;
use tracing::trace;

use super::TorrentStateLive;
use crate::peer_connection::WriterRequest;

/// How often it is thought over.
const ROUND: Duration = Duration::from_secs(10);
/// How long somebody is tried out.
const TRIAL: Duration = Duration::from_secs(30);
/// A torrent that is being fetched trades, and too many partners make for
/// small trades. One that is complete has nothing to get for it.
const FEWEST_FETCHING: usize = 4;
const FEWEST_COMPLETE: usize = 20;
const MOST: usize = 100;

/// Somebody who wants something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Asker {
    who: SocketAddr,
    /// Bytes since the last round: from them while there is anything to fetch,
    /// and to them once there is not.
    worth: u64,
    has_slot: bool,
}

#[derive(Default)]
struct Slots {
    /// What each had sent or taken by the last round.
    before: HashMap<SocketAddr, u64>,
    trying: Option<(SocketAddr, Instant)>,
    /// Who was on trial last, so that everybody has a turn.
    tried: HashMap<SocketAddr, Instant>,
}

/// How many to send to when `bps` is going out.
fn how_many(bps: u64, complete: bool) -> usize {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let by_speed = (bps as f64 / 1024.0 * 0.6).sqrt() as usize;
    let fewest = if complete {
        FEWEST_COMPLETE
    } else {
        FEWEST_FETCHING
    };
    by_speed.clamp(fewest, MOST)
}

impl Slots {
    /// Who has a slot from here on, out of everybody who wants one.
    fn share_out(&mut self, mut askers: Vec<Asker>, slots: usize, now: Instant) -> Vec<SocketAddr> {
        // Of two as good as each other, whoever has it already keeps it: changing
        // over costs both of them what was on the way.
        askers.sort_by_key(|asker| std::cmp::Reverse((asker.worth, asker.has_slot)));
        let (best, rest) = askers.split_at(askers.len().min(slots));
        let mut chosen: Vec<_> = best.iter().map(|asker| asker.who).collect();

        let still_trying = self.trying.filter(|(who, since)| {
            now - *since < TRIAL && rest.iter().any(|asker| asker.who == *who)
        });
        self.trying = still_trying.or_else(|| {
            let next = rest
                .iter()
                .min_by_key(|asker| self.tried.get(&asker.who).copied())?;
            self.tried.insert(next.who, now);
            Some((next.who, now))
        });
        chosen.extend(self.trying.map(|(who, _)| who));
        chosen
    }
}

impl TorrentStateLive {
    pub(super) async fn task_upload_slots(self: Arc<Self>) -> crate::Result<()> {
        if self.shared.options.disable_upload() {
            return Ok(());
        }
        let mut slots = Slots::default();
        loop {
            self.think_over_slots(&mut slots);
            let next = tokio::time::sleep(ROUND);
            tokio::pin!(next);
            loop {
                let newcomer = self.wants_changed.notified();
                tokio::select! {
                    () = &mut next => break,
                    // Nobody is kept waiting for the next round beside an empty slot.
                    () = newcomer => self.fill_empty_slots(),
                }
            }
        }
    }

    fn how_many_slots(&self) -> usize {
        how_many(self.up_speed_estimator.bps(), self.is_finished())
    }

    fn think_over_slots(&self, slots: &mut Slots) {
        let complete = self.is_finished();
        let mut now_at = HashMap::new();
        let mut askers = Vec::new();
        let mut to_choke = Vec::new();
        for peer in &self.peers.states {
            let Some(live) = peer.get_live() else {
                continue;
            };
            let counters = &peer.stats.counters;
            let so_far = if complete {
                &counters.uploaded_bytes
            } else {
                &counters.fetched_bytes
            }
            .load(Ordering::Relaxed);
            now_at.insert(*peer.key(), so_far);
            if live.peer_interested {
                let before = slots.before.get(peer.key()).copied().unwrap_or(0);
                askers.push(Asker {
                    who: *peer.key(),
                    worth: so_far.saturating_sub(before),
                    has_slot: live.has_slot,
                });
            } else if live.has_slot {
                to_choke.push(*peer.key());
            }
        }
        slots.before = now_at;
        slots.tried.retain(|who, _| slots.before.contains_key(who));

        let chosen = slots.share_out(askers.clone(), self.how_many_slots(), Instant::now());
        to_choke.extend(
            askers
                .iter()
                .map(|asker| asker.who)
                .filter(|who| !chosen.contains(who)),
        );
        for who in to_choke {
            self.give_slot(who, false);
        }
        for who in chosen {
            self.give_slot(who, true);
        }
    }

    fn fill_empty_slots(&self) {
        let mut left = self.how_many_slots() + 1;
        let mut waiting = Vec::new();
        for peer in &self.peers.states {
            let Some(live) = peer.get_live() else {
                continue;
            };
            if live.has_slot && live.peer_interested {
                left = left.saturating_sub(1);
            } else if live.peer_interested {
                waiting.push(*peer.key());
            }
        }
        for who in waiting.into_iter().take(left) {
            self.give_slot(who, true);
        }
    }

    fn give_slot(&self, who: SocketAddr, yes: bool) {
        self.peers.with_live_mut(who, "give_slot", |live| {
            if live.has_slot != yes {
                trace!(?who, yes, "upload slot");
                live.has_slot = yes;
                let word = if yes {
                    Message::Unchoke
                } else {
                    Message::Choke
                };
                let _ = live.tx.send(WriterRequest::Message(word));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(id: u8) -> SocketAddr {
        ([10, 0, 0, id], 1).into()
    }

    fn asker(id: u8, worth: u64) -> Asker {
        Asker {
            who: who(id),
            worth,
            has_slot: false,
        }
    }

    #[test]
    fn the_best_givers_get_the_slots_and_one_more_is_tried() {
        let mut slots = Slots::default();
        let askers: Vec<_> = (1..=9).map(|id| asker(id, u64::from(id) * 100)).collect();
        let now = Instant::now();
        let chosen = slots.share_out(askers, 4, now);
        assert_eq!(chosen[..4], [who(9), who(8), who(7), who(6)]);
        assert_eq!(chosen.len(), 5);
    }

    #[test]
    fn everybody_is_tried_in_the_end() {
        let mut slots = Slots::default();
        let mut now = Instant::now();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5 {
            let askers: Vec<_> = (1..=9).map(|id| asker(id, u64::from(id) * 100)).collect();
            let first = slots.share_out(askers.clone(), 4, now)[4];
            seen.insert(first);
            // For a whole trial, and not a round of it.
            assert_eq!(slots.share_out(askers, 4, now + ROUND)[4], first);
            now += TRIAL;
        }
        assert_eq!(seen, (1..=5).map(who).collect());
    }

    #[test]
    fn with_room_for_all_nobody_is_left_out() {
        let mut slots = Slots::default();
        let chosen = slots.share_out(vec![asker(1, 0), asker(2, 0)], 4, Instant::now());
        assert_eq!(chosen.len(), 2);
    }

    #[test]
    fn a_slot_is_not_taken_from_somebody_for_one_no_better() {
        let mut slots = Slots::default();
        let mut askers: Vec<_> = (1..=4).map(|id| asker(id, 0)).collect();
        askers[3].has_slot = true;
        assert_eq!(slots.share_out(askers, 1, Instant::now())[0], who(4));
    }

    #[test]
    fn a_quicker_line_serves_more() {
        assert_eq!(how_many(0, false), 4);
        assert_eq!(how_many(100 << 10, false), 7);
        assert_eq!(how_many(0, true), 20);
        assert_eq!(how_many(1 << 30, true), 100);
    }
}
