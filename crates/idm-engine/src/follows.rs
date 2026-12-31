//! Playlists, channels and feeds that are looked at again for what is new.
//!
//! Which videos are new is decided here, away from yt-dlp and the clock.
//! What is already there when somebody starts following a list is not new:
//! pressing one button must not start four hundred downloads. Those can be
//! ticked in the list it was pressed on.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::video::Listed;

/// How long between two looks at one list.
pub const EVERY_SECS: u64 = 6 * 3600;
/// A feed is one small file, made to be asked for often.
pub const FEED_EVERY_SECS: u64 = 3600;
/// After one that went wrong, which is usually a connection that was not up.
const AFTER_A_FAILURE_SECS: u64 = 3600;
/// As many as are worth asking a site about by itself.
pub const MOST_FOLLOWED: usize = 50;
/// The most one look may start. A channel that puts up more than this in six
/// hours is one whose addresses have all changed.
pub const MOST_AT_ONCE: usize = 30;
/// How much of a playlist is read. All of it, because most of them grow at the
/// far end.
const PLAYLIST: usize = 5000;
/// And of a channel, which has its newest first. A site gives out a dozen or
/// two at a time, and asking for years of them four times a day is slow, and
/// what gets a connection taken for a robot's.
const CHANNEL: usize = 50;
/// Remembered per list, the newest last.
const MOST_SEEN: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Follow {
    pub id: u64,
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// The videos already dealt with, or `None` before the first look.
    #[serde(default)]
    pub seen: Option<Vec<String>>,
    /// When it was last looked at, in seconds since 1970.
    #[serde(default)]
    pub checked: u64,
    #[serde(default)]
    pub error: Option<String>,
    /// How many downloads it has started.
    #[serde(default)]
    pub started: u64,
    /// RSS or Atom, read here, and not a list for yt-dlp to read.
    #[serde(default)]
    pub feed: bool,
    /// Which of its titles are wanted; see [`crate::feed::is_wanted`]. A site
    /// that lists everything it has is no use without.
    #[serde(default)]
    pub words: String,
}

impl Follow {
    pub fn new(id: u64, url: String) -> Self {
        Self {
            id,
            title: url.clone(),
            url,
            seen: None,
            checked: 0,
            error: None,
            started: 0,
            feed: false,
            words: String::new(),
        }
    }

    pub fn is_due(&self, now: u64) -> bool {
        let wait = match (self.error.is_some(), self.feed) {
            (true, _) => AFTER_A_FAILURE_SECS,
            (false, true) => FEED_EVERY_SECS,
            (false, false) => EVERY_SECS,
        };
        // Put back, the clock would otherwise say it was looked at just now
        // for however long it had been put back by.
        now < self.checked || now - self.checked >= wait
    }

    /// How many of its videos to ask for.
    ///
    /// Twice as many of a channel the first time. When one of the newest is
    /// taken down, an old one moves up into sight, and has to be known.
    pub fn to_read(&self) -> usize {
        match (is_a_channel(&self.url), &self.seen) {
            (false, _) => PLAYLIST,
            (true, None) => CHANNEL * 2,
            (true, Some(_)) => CHANNEL,
        }
    }

    /// Takes in what the list holds now, and returns what is new in it.
    pub fn take_in(&mut self, listed: &[Listed], now: u64) -> Vec<Listed> {
        self.checked = now;
        self.error = None;
        if let Some(name) = listed.iter().map(|video| &video.list).find(|name| !name.is_empty()) {
            self.title.clone_from(name);
        }
        let first = self.seen.is_none();
        let seen = self.seen.get_or_insert_default();
        let mut known: std::collections::HashSet<String> = seen.iter().cloned().collect();
        let mut new: Vec<Listed> = listed
            .iter()
            .filter(|video| known.insert(video.id.as_ref().unwrap_or(&video.url).clone()))
            .cloned()
            .collect();
        seen.extend(new.iter().map(|video| video.id.as_ref().unwrap_or(&video.url).clone()));
        if seen.len() > MOST_SEEN {
            seen.drain(..seen.len() - MOST_SEEN);
        }
        if first {
            return Vec::new();
        }
        // Only now: what was not asked for has been seen all the same, and
        // does not come back as new when somebody asks for something else.
        new.retain(|video| crate::feed::is_wanted(&video.title, &self.words));
        new.truncate(MOST_AT_ONCE);
        self.started += new.len() as u64;
        new
    }

    pub fn went_wrong(&mut self, why: String, now: u64) {
        self.checked = now;
        self.error = Some(why);
    }
}

fn is_a_channel(url: &str) -> bool {
    idm_net::Url::parse(url).is_ok_and(|url| {
        let host = url.host_str().unwrap_or_default();
        let starts: &[&str] = match host.trim_start_matches("www.").trim_start_matches("m.") {
            "youtube.com" => &["/@", "/channel/", "/c/", "/user/"],
            "vimeo.com" => &["/channels/"],
            _ => &[],
        };
        starts.iter().any(|start| url.path().starts_with(start))
    })
}

/// The address that lists the videos themselves.
///
/// A channel's front page lists its sections instead: "Videos", "Shorts".
pub fn list_of(url: &str) -> String {
    let Ok(mut parsed) = idm_net::Url::parse(url) else { return url.to_owned() };
    let host = parsed.host_str().unwrap_or_default().trim_start_matches("www.").to_owned();
    let parts: Vec<&str> = parsed.path().split('/').filter(|part| !part.is_empty()).collect();
    let front = match parts.as_slice() {
        [name] => name.starts_with('@'),
        ["channel" | "c" | "user", _] => true,
        _ => false,
    };
    if !front || !matches!(host.as_str(), "youtube.com" | "m.youtube.com") {
        return url.to_owned();
    }
    let videos = format!("/{}/videos", parts.join("/"));
    parsed.set_path(&videos);
    parsed.set_query(None);
    parsed.into()
}

pub fn load(path: &Path) -> Vec<Follow> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Written beside and moved into place, because a list that is lost is a list
/// whose every video is new again.
pub fn save(path: &Path, follows: &[Follow]) {
    let write = || -> std::io::Result<()> {
        let beside = path.with_extension("json.new");
        std::fs::write(&beside, serde_json::to_vec(follows)?)?;
        std::fs::rename(&beside, path)
    };
    if let Err(error) = write() {
        tracing::warn!(%error, "could not record which lists are followed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn videos(names: &[&str]) -> Vec<Listed> {
        names
            .iter()
            .map(|name| Listed {
                url: format!("https://v.test/{name}"),
                title: (*name).to_owned(),
                list: "A channel".to_owned(),
                name: None,
                id: None,
            })
            .collect()
    }

    #[test]
    fn only_what_comes_after_following_is_new() {
        let mut follow = Follow::new(1, "https://v.test/list".into());
        assert!(follow.is_due(EVERY_SECS), "never looked at");
        assert_eq!(follow.take_in(&videos(&["b", "a"]), 100), []);
        assert_eq!(follow.title, "A channel");
        assert_eq!(follow.take_in(&videos(&["c", "b", "a"]), 200), videos(&["c"]));
        assert_eq!(follow.take_in(&videos(&["c", "b", "a"]), 300), []);
        // One that was taken down and put back is not new.
        assert_eq!(follow.take_in(&videos(&["c"]), 400), []);
        assert_eq!(follow.take_in(&videos(&["c", "b"]), 500), []);
        assert_eq!(follow.started, 1);
    }

    #[test]
    fn a_feed_starts_what_was_asked_for_and_knows_an_entry_by_its_own_name() {
        let mut feed = Follow::new(1, "https://a.test/rss".into());
        (feed.feed, feed.words) = (true, "show -trailer".into());
        let item = |id: &str, title: &str, ticket: &str| Listed {
            url: format!("https://a.test/{id}?ticket={ticket}"),
            title: title.into(),
            id: Some(id.into()),
            ..Default::default()
        };
        feed.take_in(&[item("1", "Show 1", "a")], 100);
        let now = [
            item("1", "Show 1", "b"),
            item("2", "Show 2", "b"),
            item("2", "Show 2", "c"),
            item("3", "Show 3 trailer", "b"),
            item("4", "Something else", "b"),
        ];
        let titles: Vec<String> = feed.take_in(&now, 200).into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["Show 2"]);
        feed.words.clear();
        assert_eq!(feed.take_in(&now, 300), [], "what was passed over is not new later");
        assert!(feed.is_due(300 + FEED_EVERY_SECS) && !feed.is_due(300 + FEED_EVERY_SECS - 1));
    }

    #[test]
    fn a_list_that_is_all_new_at_once_does_not_start_hundreds() {
        let mut follow = Follow::new(1, "https://v.test/list".into());
        follow.take_in(&videos(&["old"]), 100);
        let names: Vec<String> = (0..400).map(|n| format!("n{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(follow.take_in(&videos(&names), 200).len(), MOST_AT_ONCE);
        assert_eq!(follow.take_in(&videos(&names), 300), [], "nor the rest the next time");
    }

    #[test]
    fn it_is_looked_at_four_times_a_day_and_sooner_after_a_failure() {
        let mut follow = Follow::new(1, String::new());
        follow.take_in(&[], 10_000);
        assert!(!follow.is_due(10_000 + EVERY_SECS - 1));
        assert!(follow.is_due(10_000 + EVERY_SECS));
        assert!(follow.is_due(9_000), "the clock was put back");
        follow.went_wrong("no network".into(), 20_000);
        assert!(follow.is_due(20_000 + 3600) && !follow.is_due(20_000 + 3599));
        assert!(follow.seen.is_some(), "a failure forgets nothing");
    }

    #[test]
    fn a_channel_is_not_read_to_the_end_every_time_and_a_playlist_is() {
        let mut channel = Follow::new(1, "https://www.youtube.com/@some.one/videos".into());
        let first = channel.to_read();
        channel.take_in(&videos(&["a"]), 100);
        assert!(channel.to_read() < first && first <= 100);
        let mut playlist = Follow::new(2, "https://www.youtube.com/playlist?list=PLx".into());
        playlist.take_in(&videos(&["a"]), 100);
        assert_eq!(playlist.to_read(), PLAYLIST);
    }

    #[test]
    fn a_channel_means_its_videos() {
        for (given, wanted) in [
            ("https://www.youtube.com/@some.one", "https://www.youtube.com/@some.one/videos"),
            ("https://youtube.com/channel/UCx/?a=b", "https://youtube.com/channel/UCx/videos"),
            (
                "https://www.youtube.com/@some.one/shorts",
                "https://www.youtube.com/@some.one/shorts",
            ),
            (
                "https://www.youtube.com/playlist?list=PLx",
                "https://www.youtube.com/playlist?list=PLx",
            ),
            ("https://vimeo.com/channels/staff", "https://vimeo.com/channels/staff"),
        ] {
            assert_eq!(list_of(given), wanted);
        }
    }

    #[test]
    fn they_are_still_followed_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("follows.json");
        assert_eq!(load(&path), []);
        let mut follow = Follow::new(3, "https://v.test/list".into());
        follow.take_in(&videos(&["a"]), 100);
        save(&path, std::slice::from_ref(&follow));
        save(&path, std::slice::from_ref(&follow));
        assert_eq!(load(&path), [follow]);
    }
}
