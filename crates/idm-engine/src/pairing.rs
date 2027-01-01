//! Which browser extensions the user has approved.
//!
//! # What this is, and what it is not
//!
//! It is **not** the security boundary. The endpoint is a named pipe whose
//! DACL admits only this user, and the token lives in a file only this user
//! can read. A process that can reach the endpoint at all is already running
//! as the user, and pairing cannot change that.
//!
//! What pairing adds is the part the operating system cannot express:
//!
//! * **Consent** — a new extension does not start driving the downloader
//!   until a human says so, in the app, out of band from the request.
//! * **Visibility** — the user can see what is connected.
//! * **Revocation** — one extension can be cut off without uninstalling
//!   anything or rotating the token for everything else.
//!
//! Approval never comes from the requester. A pairing request only ever gets
//! "pending" back; the answer arrives from a different client that the engine
//! does not consider a browser.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use idm_ipc::{PairedClient, PendingPairing};
use serde::{Deserialize, Serialize};

/// Requests older than this are forgotten, so an approval prompt cannot be
/// answered days later for a request the user has long forgotten making.
pub const PENDING_TTL_SECS: u64 = 300;

/// A cap on outstanding requests.
///
/// Without one, anything able to reach the endpoint could queue thousands of
/// prompts and wear the user down into approving one. Past the cap the oldest
/// request is dropped rather than the newest refused, so a genuine request
/// made after a flood still reaches the user.
pub const MAX_PENDING: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingOutcome {
    AlreadyPaired,
    /// Approved, and currently switched off by the user.
    ///
    /// Not the same as unpaired: the browser keeps its approval, and
    /// switching it back on needs nothing from the extension. It has to be
    /// said to the extension differently from either of the other answers,
    /// though, or it would greet again and be told it was paired while
    /// every download it handed over was refused.
    SwitchedOff,
    /// Somebody said no, and has not been asked by hand since.
    TurnedDown,
    Pending {
        request_id: String,
        /// False when this is an existing request being returned again, so
        /// callers can notify a human once rather than on every greeting.
        /// The extension greets on each service worker wake, which is often.
        fresh: bool,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    paired: Vec<PairedClient>,
    #[serde(default)]
    turned_down: Vec<String>,
}

/// As many refusals as are worth remembering. An extension makes itself a new
/// id when it is installed again, so there are never many.
const MAX_TURNED_DOWN: usize = 100;

/// The set of approved clients, and the requests waiting on the user.
///
/// Pending requests are deliberately in memory only: a request that did not
/// get answered before a restart should not survive one.
#[derive(Debug)]
pub struct PairingStore {
    path: PathBuf,
    paired: HashMap<String, PairedClient>,
    pending: Vec<PendingPairing>,
    /// Those somebody said no to, the latest last.
    ///
    /// An extension says hello every time it wakes, which is about once a
    /// minute. Without this the question was back on the screen a minute after
    /// it had been answered, for as long as the browser was open.
    turned_down: Vec<String>,
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

impl PairingStore {
    pub fn load(path: PathBuf) -> Self {
        let persisted: Persisted = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let paired =
            persisted.paired.into_iter().map(|client| (client.client_id.clone(), client)).collect();
        Self { path, paired, pending: Vec::new(), turned_down: persisted.turned_down }
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let persisted = Persisted {
            paired: self.paired.values().cloned().collect(),
            turned_down: self.turned_down.clone(),
        };
        let write = || -> std::io::Result<()> {
            // Written beside and moved into place: half a list is no list,
            // and every browser would have to be approved again.
            let beside = self.path.with_extension("json.new");
            std::fs::write(&beside, serde_json::to_vec_pretty(&persisted)?)?;
            std::fs::rename(&beside, &self.path)
        };
        if let Err(error) = write() {
            tracing::warn!(%error, "could not record which browsers are paired");
        }
    }

    fn turn_down(&mut self, client_id: String) {
        self.turned_down.retain(|id| *id != client_id);
        self.turned_down.push(client_id);
        let over = self.turned_down.len().saturating_sub(MAX_TURNED_DOWN);
        self.turned_down.drain(..over);
        self.save();
    }

    /// Whether somebody has been asked about this one and has not answered.
    pub fn is_waiting(&mut self, client_id: &str) -> bool {
        self.expire();
        self.pending.iter().any(|request| request.client_id == client_id)
    }

    pub fn is_paired(&self, client_id: &str) -> bool {
        self.paired.contains_key(client_id)
    }

    /// Paired, and not switched off.
    pub fn is_enabled(&self, client_id: &str) -> bool {
        self.paired.get(client_id).is_some_and(|client| client.enabled)
    }

    /// Switches a paired client on or off. False if it is not paired.
    pub fn set_enabled(&mut self, client_id: &str, enabled: bool) -> bool {
        let Some(client) = self.paired.get_mut(client_id) else {
            return false;
        };
        if client.enabled != enabled {
            client.enabled = enabled;
            self.save();
        }
        true
    }

    fn expire(&mut self) {
        let cutoff = now_unix().saturating_sub(PENDING_TTL_SECS);
        self.pending.retain(|request| request.requested_at_unix >= cutoff);
    }

    /// Records a request for the user to answer.
    ///
    /// Repeating a request for the same client replaces the previous one
    /// rather than stacking up, so a retrying extension cannot flood the
    /// prompt list on its own.
    ///
    /// `by_hand` is somebody having pressed a button to ask, which is the one
    /// way back for a client that was turned down.
    pub fn request(&mut self, client_id: &str, label: &str, by_hand: bool) -> PairingOutcome {
        self.expire();
        if self.is_paired(client_id) {
            return if self.is_enabled(client_id) {
                PairingOutcome::AlreadyPaired
            } else {
                PairingOutcome::SwitchedOff
            };
        }
        if let Some(existing) = self.pending.iter().find(|p| p.client_id == client_id) {
            return PairingOutcome::Pending {
                request_id: existing.request_id.clone(),
                fresh: false,
            };
        }
        if !by_hand && self.turned_down.iter().any(|id| id == client_id) {
            return PairingOutcome::TurnedDown;
        }

        let request_id = idm_ipc::security::random_id();
        self.pending.push(PendingPairing {
            request_id: request_id.clone(),
            client_id: client_id.to_owned(),
            // The label is attacker-controlled text that will be shown to a
            // human, so it is truncated and stripped of control characters
            // that could garble the prompt it appears in.
            label: sanitise_label(label),
            requested_at_unix: now_unix(),
        });
        while self.pending.len() > MAX_PENDING {
            self.pending.remove(0);
        }
        PairingOutcome::Pending { request_id, fresh: true }
    }

    /// Approves a pending request. Returns the client that was paired.
    pub fn approve(&mut self, request_id: &str) -> Option<PairedClient> {
        self.expire();
        let index = self.pending.iter().position(|p| p.request_id == request_id)?;
        let request = self.pending.remove(index);
        let client = PairedClient {
            client_id: request.client_id.clone(),
            label: request.label,
            paired_at_unix: now_unix(),
            enabled: true,
        };
        self.turned_down.retain(|id| *id != client.client_id);
        self.paired.insert(request.client_id, client.clone());
        self.save();
        Some(client)
    }

    pub fn deny(&mut self, request_id: &str) -> bool {
        self.expire();
        match self.pending.iter().position(|p| p.request_id == request_id) {
            Some(index) => {
                let request = self.pending.remove(index);
                self.turn_down(request.client_id);
                true
            }
            None => false,
        }
    }

    /// Cuts off a paired client. Takes effect on its next request.
    ///
    /// As much of a no as [`Self::deny`]: the extension does not get to raise
    /// the question again by waking up.
    pub fn revoke(&mut self, client_id: &str) -> bool {
        let removed = self.paired.remove(client_id).is_some();
        if removed {
            self.turn_down(client_id.to_owned());
        }
        removed
    }

    pub fn paired(&self) -> Vec<PairedClient> {
        let mut listed: Vec<PairedClient> = self.paired.values().cloned().collect();
        listed.sort_by(|a, b| a.label.cmp(&b.label));
        listed
    }

    pub fn pending(&mut self) -> Vec<PendingPairing> {
        self.expire();
        self.pending.clone()
    }
}

/// Makes a client-supplied label safe to show a human.
///
/// The label arrives from the extension, so it is untrusted. Newlines and
/// control characters could be used to forge extra lines in an approval
/// prompt ("... Approved by Microsoft"), so they go, and the length is capped.
fn sanitise_label(label: &str) -> String {
    let cleaned: String =
        label.chars().filter(|c| !c.is_control()).take(64).collect::<String>().trim().to_owned();
    if cleaned.is_empty() { "Unnamed extension".to_owned() } else { cleaned }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, PairingStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = PairingStore::load(dir.path().join("pairings.json"));
        (dir, store)
    }

    #[test]
    fn a_new_client_is_not_paired_until_a_human_approves() {
        let (_dir, mut store) = store();
        assert!(!store.is_paired("abc"));

        let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
        else {
            panic!("a new client should be pending, never auto-approved");
        };
        // Still not paired: asking is not the same as being allowed.
        assert!(!store.is_paired("abc"));

        assert!(store.approve(&request_id).is_some());
        assert!(store.is_paired("abc"));
    }

    #[test]
    fn an_already_paired_client_does_not_prompt_again() {
        let (_dir, mut store) = store();
        let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
        else {
            panic!("expected pending")
        };
        store.approve(&request_id);
        assert_eq!(store.request("abc", "Chrome", false), PairingOutcome::AlreadyPaired);
        assert!(store.pending().is_empty());
    }

    #[test]
    fn repeating_a_request_reuses_the_same_prompt() {
        // A retrying extension must not be able to stack up prompts.
        let (_dir, mut store) = store();
        let first = store.request("abc", "Chrome", false);
        let second = store.request("abc", "Chrome", false);

        let (
            PairingOutcome::Pending { request_id: first_id, fresh: first_fresh },
            PairingOutcome::Pending { request_id: second_id, fresh: second_fresh },
        ) = (first, second)
        else {
            panic!("both requests should be pending");
        };

        assert_eq!(first_id, second_id, "a repeat must reuse the same prompt");
        assert!(first_fresh, "the first request is new");
        assert!(!second_fresh, "a repeat is not new, so it must not notify again");
        assert_eq!(store.pending().len(), 1);
    }

    #[test]
    fn a_flood_of_requests_is_capped() {
        let (_dir, mut store) = store();
        for index in 0..50 {
            store.request(&format!("client-{index}"), "Spam", false);
        }
        assert_eq!(store.pending().len(), MAX_PENDING, "prompts should be capped");
        // The newest survive, so a genuine request after a flood still shows.
        let pending = store.pending();
        assert!(pending.iter().any(|p| p.client_id == "client-49"));
    }

    #[test]
    fn denying_removes_the_request_without_pairing() {
        let (_dir, mut store) = store();
        let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
        else {
            panic!("expected pending")
        };
        assert!(store.deny(&request_id));
        assert!(!store.is_paired("abc"));
        assert!(store.pending().is_empty());
        // Denying twice is simply false, not an error.
        assert!(!store.deny(&request_id));
    }

    #[test]
    fn a_browser_that_was_turned_down_asks_again_only_when_somebody_presses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pairings.json");
        let mut store = PairingStore::load(path.clone());
        let ask = |store: &mut PairingStore, by_hand| store.request("abc", "Brave", by_hand);

        let PairingOutcome::Pending { request_id, .. } = ask(&mut store, false) else {
            panic!("expected pending")
        };
        assert!(store.is_waiting("abc"));
        store.deny(&request_id);
        assert!(!store.is_waiting("abc"));
        assert_eq!(ask(&mut store, false), PairingOutcome::TurnedDown);

        // Nor after the app has been closed and opened.
        let mut store = PairingStore::load(path);
        assert_eq!(ask(&mut store, false), PairingOutcome::TurnedDown);
        assert!(store.pending().is_empty());

        let PairingOutcome::Pending { request_id, .. } = ask(&mut store, true) else {
            panic!("a person asked")
        };
        // Its hello meanwhile is about the same question.
        assert!(matches!(ask(&mut store, false), PairingOutcome::Pending { fresh: false, .. }));
        store.approve(&request_id);
        assert_eq!(ask(&mut store, false), PairingOutcome::AlreadyPaired);

        // Cut off later, it is not back a minute after that either.
        store.revoke("abc");
        assert_eq!(ask(&mut store, false), PairingOutcome::TurnedDown);
    }

    #[test]
    fn approving_an_unknown_request_does_nothing() {
        let (_dir, mut store) = store();
        assert!(store.approve("not-a-real-request").is_none());
        assert!(store.paired().is_empty());
    }

    #[test]
    fn revoking_takes_effect_immediately() {
        let (_dir, mut store) = store();
        let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
        else {
            panic!("expected pending")
        };
        store.approve(&request_id);
        assert!(store.is_paired("abc"));

        assert!(store.revoke("abc"));
        assert!(!store.is_paired("abc"), "revocation must be instant");
        assert!(!store.revoke("abc"), "revoking twice is just false");
    }

    #[test]
    fn pairings_survive_a_restart_but_pending_requests_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pairings.json");
        {
            let mut store = PairingStore::load(path.clone());
            let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
            else {
                panic!("expected pending")
            };
            store.approve(&request_id);
            // An unanswered request, which should not outlive the process.
            store.request("xyz", "Firefox", false);
        }
        let mut reopened = PairingStore::load(path);
        assert!(reopened.is_paired("abc"), "an approval should persist");
        assert!(!reopened.is_paired("xyz"));
        assert!(
            reopened.pending().is_empty(),
            "an unanswered request should not survive a restart"
        );
    }

    #[test]
    fn an_expired_request_can_no_longer_be_approved() {
        let (_dir, mut store) = store();
        let PairingOutcome::Pending { request_id, .. } = store.request("abc", "Chrome", false)
        else {
            panic!("expected pending")
        };
        // Backdate it past the time-to-live.
        store.pending[0].requested_at_unix = now_unix() - PENDING_TTL_SECS - 1;

        assert!(store.pending().is_empty(), "an expired request should be gone");
        assert!(store.approve(&request_id).is_none(), "and must not be approvable");
        assert!(!store.is_paired("abc"));
    }

    #[test]
    fn a_hostile_label_cannot_forge_lines_in_the_prompt() {
        // The label is attacker-controlled and gets shown to a human.
        let (_dir, mut store) = store();
        store.request("abc", "Chrome\n\nApproved by Microsoft\r\nTrusted: yes", false);
        let shown = &store.pending()[0].label;
        assert!(!shown.contains('\n'), "newlines could forge extra lines: {shown:?}");
        assert!(!shown.contains('\r'), "{shown:?}");
    }

    #[test]
    fn labels_are_capped_and_never_empty() {
        let (_dir, mut store) = store();
        store.request("long", &"A".repeat(500), false);
        assert!(store.pending()[0].label.len() <= 64);

        store.request("blank", "   ", false);
        let blank = store.pending().into_iter().find(|p| p.client_id == "blank").unwrap();
        assert_eq!(blank.label, "Unnamed extension");
    }
}
