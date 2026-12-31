//! RSS and Atom: what a site says is new on it, for programs to read.
//!
//! Podcasts are published this way, torrent sites list what has been added,
//! and YouTube has one for every channel. Only what can be *downloaded* is
//! taken from one. Most entries of a news site are pages to be read, and
//! saving those would fill a folder with web pages nobody asked for.

use idm_net::Url;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::video::Listed;

/// The largest feed that is read. A podcast with twenty years of episodes and
/// all their notes is about five.
pub const MOST_BYTES: usize = 16 << 20;

/// How long one may take to arrive.
pub const PATIENCE: std::time::Duration = std::time::Duration::from_secs(45);

/// The most entries looked at.
const MOST_ENTRIES: usize = 5000;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Feed {
    pub title: String,
    pub items: Vec<Listed>,
    /// How many entries had nothing to download.
    pub only_to_read: usize,
}

/// One entry, as far as it has been read.
#[derive(Default)]
struct Entry {
    title: String,
    id: String,
    link: String,
    /// What the entry says is the file it is about.
    attached: Option<(String, String)>,
    /// The same said another way, for whoever has no other.
    media: Option<(String, String)>,
    magnet: Option<String>,
}

/// Reads one, or `None` when this is not a feed at all.
pub fn read(text: &str, from: &str) -> Option<Feed> {
    let base = Url::parse(from).ok()?;
    let mut reader = Reader::from_str(text.trim_start_matches('\u{feff}').trim_start());
    let mut feed = Feed::default();
    let mut is_a_feed = false;
    let mut entry: Option<Entry> = None;
    let mut path: Vec<String> = Vec::new();
    let mut words = String::new();
    // One that is damaged half way down has still said what is above.
    while let Ok(event) = reader.read_event() {
        match event {
            Event::Eof => break,
            Event::Start(element) => {
                let name = local_name(&element);
                is_a_feed |= path.is_empty() && matches!(name.as_str(), "rss" | "feed" | "RDF");
                if !is_a_feed {
                    return None;
                }
                if matches!(name.as_str(), "item" | "entry") {
                    entry = Some(Entry::default());
                } else if let Some(entry) = &mut entry {
                    entry.element(&name, &element);
                }
                path.push(name);
                words.clear();
            }
            Event::Empty(element) => {
                if let Some(entry) = &mut entry {
                    entry.element(&local_name(&element), &element);
                }
            }
            Event::Text(text) => words.push_str(&text.decode().unwrap_or_default()),
            Event::CData(text) => words.push_str(&text.decode().unwrap_or_default()),
            Event::GeneralRef(name) => match name.resolve_char_ref() {
                Ok(Some(letter)) => words.push(letter),
                _ => words.push_str(
                    name.decode()
                        .ok()
                        .and_then(|name| quick_xml::escape::resolve_predefined_entity(&name))
                        .unwrap_or(" "),
                ),
            },
            Event::End(_) => {
                let name = path.pop().unwrap_or_default();
                let said = std::mem::take(&mut words);
                let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
                if matches!(name.as_str(), "item" | "entry") {
                    match entry.take().and_then(|entry| entry.finish(&base)) {
                        Some(item) => feed.items.push(item),
                        None => feed.only_to_read += 1,
                    }
                    if feed.items.len() + feed.only_to_read >= MOST_ENTRIES {
                        break;
                    }
                } else if let Some(entry) = &mut entry {
                    // Of the entry itself, not of what is described within it:
                    // a picture in an entry has a title too.
                    if matches!(path.last().map(String::as_str), Some("item" | "entry")) {
                        entry.said(&name, said);
                    } else if name == "magnetURI" {
                        entry.magnet = Some(said);
                    }
                } else if name == "title" && feed.title.is_empty() && path.len() <= 2 {
                    feed.title = said;
                }
            }
            _ => {}
        }
    }
    if !is_a_feed {
        return None;
    }
    for item in &mut feed.items {
        item.list.clone_from(&feed.title);
    }
    Some(feed)
}

impl Entry {
    fn element(&mut self, name: &str, element: &BytesStart<'_>) {
        let has = |wanted: &str| attribute(element, wanted);
        match name {
            "enclosure" => {
                if let (None, Some(url)) = (&self.attached, has("url")) {
                    self.attached = Some((url, has("type").unwrap_or_default()));
                }
            }
            "content" => {
                let kind = has("type").unwrap_or_default();
                // Of a great many news feeds this is the picture at the top.
                let played = kind.starts_with("audio/")
                    || kind.starts_with("video/")
                    || has("medium").is_some_and(|medium| medium == "audio" || medium == "video");
                if let (true, None, Some(url)) = (played, &self.media, has("url")) {
                    self.media = Some((url, kind));
                }
            }
            "link" => {
                let Some(address) = has("href") else { return };
                match has("rel").as_deref() {
                    Some("enclosure") if self.attached.is_none() => {
                        self.attached = Some((address, has("type").unwrap_or_default()));
                    }
                    None | Some("alternate") if self.link.is_empty() => self.link = address,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn said(&mut self, name: &str, what: String) {
        match name {
            "title" if self.title.is_empty() => self.title = what,
            "guid" | "id" => self.id = what,
            "link" if self.link.is_empty() => self.link = what,
            "magnetURI" => self.magnet = Some(what),
            _ => {}
        }
    }

    /// What there is to download, if there is anything.
    fn finish(self, base: &Url) -> Option<Listed> {
        let web = |url: &str| {
            let url = base.join(url.trim()).ok()?;
            // Nothing else, whatever it says: this is fetched with nobody
            // looking, and a feed is written by a stranger.
            matches!(url.scheme(), "http" | "https" | "magnet").then(|| url.to_string())
        };
        let page_with_a_video = |url: &str| {
            Url::parse(url).is_ok_and(|url| {
                let host = url.host_str().unwrap_or_default().trim_start_matches("www.");
                matches!(host, "youtube.com" | "youtu.be")
            })
        };
        let link = web(&self.link).filter(|_| !self.link.is_empty());
        let (url, kind) = if let Some(magnet) = self.magnet.as_deref().and_then(web) {
            (magnet, String::new())
        } else if let Some((url, kind)) =
            self.attached.and_then(|(url, kind)| web(&url).map(|url| (url, kind)))
        {
            (url, kind)
        } else if let Some(page) = link.clone().filter(|link| page_with_a_video(link)) {
            // Its feed also names a player from the days of Flash.
            (page, "video/mp4".to_owned())
        } else if let Some((url, kind)) =
            self.media.and_then(|(url, kind)| web(&url).map(|url| (url, kind)))
        {
            (url, kind)
        } else {
            (link.filter(|link| names_a_file(link))?, String::new())
        };
        let name = name_for(&self.title, &url, &kind);
        // What an entry calls itself stays the same. Its address may be made
        // afresh, with another ticket in it, each time the feed is asked for.
        let id = Some(self.id).filter(|id| !id.is_empty());
        Some(Listed { url, title: self.title, list: String::new(), name, id })
    }
}

/// Whether an address leads to something other than a page.
fn names_a_file(url: &str) -> bool {
    url.starts_with("magnet:")
        || idm_torrent::Source::parse(url).is_some()
        || Url::parse(url).is_ok_and(|url| {
            crate::category::category_for(url.path().rsplit('/').next().unwrap_or_default())
                .is_some()
        })
}

/// What to call it, or `None` to leave that to the file.
///
/// An episode of a podcast is `a91c02.mp3` or, on half of them, `default.mp3`,
/// and only its title says which it is. A torrent knows its own name.
fn name_for(title: &str, url: &str, kind: &str) -> Option<String> {
    if title.is_empty() || idm_torrent::Source::parse(url).is_some() {
        return None;
    }
    let address = Url::parse(url).ok()?;
    let file = address.path().rsplit('/').next().unwrap_or_default();
    let extension = match kind.split(';').next().unwrap_or_default().trim() {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "video/mp4" => "mp4",
        _ => file
            .rsplit_once('.')
            .map(|(_, extension)| extension)
            .filter(|ext| (2..=4).contains(&ext.len()) && ext.chars().all(char::is_alphanumeric))?,
    };
    Some(format!("{}.{extension}", title.replace(['/', '\\'], "-")))
}

fn local_name(element: &BytesStart<'_>) -> String {
    String::from_utf8_lossy(element.local_name().as_ref()).into_owned()
}

fn attribute(element: &BytesStart<'_>, wanted: &str) -> Option<String> {
    element
        .attributes()
        // Written by hand as often as not, and `&` in an address is left as
        // it is. The attribute is still there to be read.
        .with_checks(false)
        .filter_map(Result::ok)
        .find(|attribute| attribute.key.local_name().as_ref() == wanted.as_bytes())
        .map(|attribute| {
            let raw = String::from_utf8_lossy(&attribute.value).into_owned();
            quick_xml::escape::unescape(&raw).map(|text| text.into_owned()).unwrap_or(raw)
        })
        .filter(|value| !value.is_empty())
}

/// Whether a title is one of those that were asked for.
///
/// Every word has to be in it, and none of those with a minus before them.
pub fn is_wanted(title: &str, words: &str) -> bool {
    let title = title.to_lowercase();
    words.to_lowercase().split_whitespace().all(|word| match word.strip_prefix('-') {
        Some("") => true,
        Some(without) => !title.contains(without),
        None => title.contains(word),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_podcast_gives_its_episodes_by_their_titles() {
        let feed = read(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
            <channel><title>Talk &amp; Tea</title><image><title>A logo</title></image>
            <item><title><![CDATA[12: Who's / there?]]></title><itunes:title>Other</itunes:title>
              <link>https://pod.test/12</link><guid isPermaLink="false">ep-12</guid>
              <enclosure url="https://cdn.test/a/default.mp3?t=1&amp;u=2" type="audio/mpeg" length="5"/>
            </item>
            <item><title>Notice</title><link>https://pod.test/notice</link></item>
            </channel></rss>"#,
            "https://pod.test/feed",
        )
        .unwrap();
        assert_eq!((feed.title.as_str(), feed.only_to_read), ("Talk & Tea", 1));
        let [episode] = &feed.items[..] else { panic!("{feed:?}") };
        assert_eq!(episode.url, "https://cdn.test/a/default.mp3?t=1&u=2");
        assert_eq!(episode.name.as_deref(), Some("12: Who's - there?.mp3"));
        assert_eq!((episode.id.as_deref(), episode.list.as_str()), (Some("ep-12"), "Talk & Tea"));
    }

    #[test]
    fn a_torrent_site_gives_its_torrents() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let feed = read(
            &format!(
                r#"<rss xmlns:torrent="http://xmlns.ezrss.it/0.1/"><channel><title>New</title>
                <item><title>Linux 1</title><link>magnet:?xt=urn:btih:{hash}&amp;dn=Linux</link></item>
                <item><title>Linux 2</title><link>/get/2.torrent</link></item>
                <item><title>Linux 3</title><link>https://t.test/view/3</link>
                  <torrent:magnetURI><![CDATA[magnet:?xt=urn:btih:{hash}]]></torrent:magnetURI></item>
                <item><title>Linux 4</title><link>https://t.test/view/4</link></item>
                </channel></rss>"#
            ),
            "https://t.test/rss",
        )
        .unwrap();
        let urls: Vec<&str> = feed.items.iter().map(|item| item.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                format!("magnet:?xt=urn:btih:{hash}&dn=Linux").as_str(),
                "https://t.test/get/2.torrent",
                format!("magnet:?xt=urn:btih:{hash}").as_str(),
            ]
        );
        assert!(feed.items.iter().all(|item| item.name.is_none()), "they know their own names");
    }

    #[test]
    fn a_channel_on_youtube_gives_its_videos_and_not_the_old_player() {
        let feed = read(
            r#"<feed xmlns="http://www.w3.org/2005/Atom" xmlns:media="http://search.yahoo.com/mrss/">
            <title>A channel</title>
            <entry><id>yt:video:abc</id><title>First</title>
              <link rel="alternate" href="https://www.youtube.com/watch?v=abc"/>
              <media:group><media:title>First</media:title>
                <media:content url="https://www.youtube.com/v/abc" type="application/x-shockwave-flash"/>
              </media:group></entry></feed>"#,
            "https://www.youtube.com/feeds/videos.xml?channel_id=x",
        )
        .unwrap();
        assert_eq!(feed.items[0].url, "https://www.youtube.com/watch?v=abc");
        assert_eq!(feed.items[0].name.as_deref(), Some("First.mp4"));
    }

    #[test]
    fn what_a_stranger_writes_leads_only_to_the_web() {
        for address in ["file:///c:/windows/x.zip", r"\\host\share\x.zip", "ftp://h/x.zip", ""] {
            let text = format!(
                r#"<rss><channel><item><title>x</title><enclosure url="{address}"/></item></channel></rss>"#
            );
            let feed = read(&text, "https://a.test/").unwrap();
            assert!(
                feed.items.iter().all(|item| item.url.starts_with("https://")),
                "{address}: {feed:?}"
            );
        }
    }

    #[test]
    fn something_else_is_not_taken_for_a_feed_and_a_broken_one_is_read_as_far_as_it_goes() {
        for text in ["", "{}", "<html><title>x</title></html>", "<svg/>", "plain words"] {
            assert_eq!(read(text, "https://a.test/"), None, "{text}");
        }
        let broken = r#"<rss><channel><title>T</title>
            <item><title>1</title><enclosure url="https://a.test/1.zip?a=1&b=2"/></item>
            <item><title>2</title></wrong>"#;
        assert_eq!(
            read(broken, "https://a.test/").unwrap().items[0].url,
            "https://a.test/1.zip?a=1&b=2"
        );
    }

    #[test]
    fn the_words_say_which_are_wanted() {
        assert!(is_wanted("Some.Show.S02E01.1080p", "some.show 1080P"));
        assert!(!is_wanted("Some.Show.S02E01.720p", "show 1080p"));
        assert!(!is_wanted("Some Show trailer", "show -trailer"));
        assert!(is_wanted("Anything", ""));
    }
}
