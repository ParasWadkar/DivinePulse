//! DivinePulse: web servers that hold what a torrent holds (BEP 19).
//!
//! Many torrents name one or more: most Linux images, everything from the
//! Internet Archive. Such a server never chokes, never leaves and is there
//! when nobody else is, so a torrent that ignores it waits for strangers beside
//! an open door.
//!
//! Each is treated as a few more peers. They take whole stretches of pieces
//! nobody has begun, since a request costs a journey there and back however
//! little it brings, and at the end they help out like anybody else. What comes
//! goes the same way as what peers send, hash and all.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use futures::StreamExt;
use librqbit_core::{constants::CHUNK_SIZE, lengths::ChunkInfo};
use peer_binary_protocol::Piece;
use tracing::{debug, debug_span};
use url::Url;

use super::{AtomicPeerCounters, TorrentStateLive, TorrentStateLocked};
use crate::{Error, file_info::FileInfo, piece_tracker::WantBlock};

/// Connections to one server.
const WORKERS: u16 = 4;
/// How many seconds of a connection's own speed to ask for in one go. Enough
/// that the journey is nothing beside it, and little enough that what a slow
/// server holds on to is not missed.
const SECONDS_A_REQUEST: f64 = 3.0;
const FIRST_REQUEST: u64 = 4 << 20;
const LARGEST_REQUEST: u64 = 64 << 20;
/// A server that sends nothing for this long is not going to.
const SILENCE: Duration = Duration::from_secs(15);

pub(crate) struct WebSeed {
    url: Url,
    counters: Arc<AtomicPeerCounters>,
    /// It has not got this, or not as it should be.
    useless: AtomicBool,
    workers: AtomicU32,
}

/// What a web server has given.
#[derive(Debug, Clone)]
pub struct WebSeedStats {
    pub url: Url,
    pub fetched_bytes: u64,
    /// Whether it is giving, as opposed to not having given anything yet or
    /// having turned out to be no use.
    pub working: bool,
}

/// Whether to try again.
enum Trouble {
    Hopeless(anyhow::Error),
    Passing(anyhow::Error),
}

impl From<anyhow::Error> for Trouble {
    fn from(error: anyhow::Error) -> Self {
        Self::Passing(error)
    }
}

/// Whether an address is on this machine or this network, as far as the
/// address alone says.
pub(crate) fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|ip| ip.is_loopback() || ip.is_private())
        }
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name.eq_ignore_ascii_case("localhost")
                || name.to_ascii_lowercase().ends_with(".localhost")
                || name.to_ascii_lowercase().ends_with(".local")
                || !name.contains('.')
        }
        None => true,
    }
}

/// Whether an address a stranger put in a torrent may be fetched from.
///
/// One on this network could be a router's "restart" page. Holding a file
/// for a torrent takes no question mark, and doing something nearly always
/// does.
pub(crate) fn may_be_asked(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && !(is_local(url) && url.query().is_some())
}

/// Where on a server each file of a torrent is.
///
/// `names` is the torrent's own name for itself and then for the file, which is
/// not always what the file is called here.
fn address_of(seed: &Url, one_file: bool, names: &[String]) -> Option<Url> {
    if one_file && !seed.path().ends_with('/') {
        return Some(seed.clone());
    }
    let mut url = seed.clone();
    url.path_segments_mut().ok()?.pop_if_empty().extend(names);
    Some(url)
}

/// The files a stretch of a torrent lies in, and where in each.
fn files_under(files: &[FileInfo], stretch: Range<u64>) -> Vec<(usize, Range<u64>)> {
    files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let from = stretch.start.max(file.offset_in_torrent);
            let to = stretch.end.min(file.offset_in_torrent + file.len);
            (from < to).then(|| {
                (
                    index,
                    from - file.offset_in_torrent..to - file.offset_in_torrent,
                )
            })
        })
        .collect()
}

impl TorrentStateLive {
    /// Puts every web server the torrent names to work, and any named later.
    pub(super) async fn task_web_seeds(self: Arc<Self>) -> crate::Result<()> {
        let mut known = HashSet::new();
        loop {
            let news = self.shared.web_seeds_changed.notified();
            let named = self.shared.web_seeds.read().clone();
            for url in named {
                if !may_be_asked(&url) || !known.insert(url.clone()) {
                    continue;
                }
                let seed = Arc::new(WebSeed {
                    url,
                    counters: Default::default(),
                    useless: AtomicBool::new(false),
                    workers: AtomicU32::new(0),
                });
                self.web_seeds.write().push(seed.clone());
                self.start_web_worker(&seed);
            }
            news.await;
        }
    }

    pub fn web_seeds(&self) -> Vec<WebSeedStats> {
        self.web_seeds
            .read()
            .iter()
            .map(|seed| WebSeedStats {
                url: seed.url.clone(),
                fetched_bytes: seed.counters.fetched_bytes.load(Ordering::Relaxed),
                working: !seed.useless.load(Ordering::Relaxed)
                    && seed.counters.fetched_bytes.load(Ordering::Relaxed) > 0,
            })
            .collect()
    }

    fn start_web_worker(self: &Arc<Self>, seed: &Arc<WebSeed>) {
        let number = seed.workers.fetch_add(1, Ordering::Relaxed);
        if number >= u32::from(WORKERS) {
            return;
        }
        // Peers are told apart by address, and this one has none of its own: one
        // out of the block set aside for going nowhere.
        let which = WEB_WORKERS.fetch_add(1, Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation)]
        let ip = Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, (which >> 16) as u16, which as u16);
        self.spawn(
            debug_span!(parent: self.shared.span.clone(), "web_seed", url = %seed.url, number),
            format!("[{}]web_seed", self.shared.id),
            self.clone()
                .task_web_worker(seed.clone(), SocketAddr::new(IpAddr::V6(ip), 1)),
        );
    }

    async fn task_web_worker(
        self: Arc<Self>,
        seed: Arc<WebSeed>,
        me: SocketAddr,
    ) -> crate::Result<()> {
        let mut rate: Option<f64> = None;
        let mut failures = 0u32;
        while !seed.useless.load(Ordering::Relaxed) {
            if self.is_finished_and_no_active_streams() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            let new_pieces = self.new_pieces_notify.notified();
            let blocks = self.blocks_for_web_seed(me, rate)?;
            if blocks.is_empty() {
                tokio::select! {
                    _ = new_pieces => {},
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {},
                }
                continue;
            }

            let outcome = self.fetch_from_web(&seed, me, &blocks, &mut rate).await;
            // Whatever did not come is for others.
            if self.lock_write("web_seed").get_pieces_mut()?.release(me) {
                self.new_pieces_notify.notify_waiters();
            }
            match outcome {
                Ok(()) => {
                    failures = 0;
                    // It works, so more of it.
                    if seed.workers.load(Ordering::Relaxed) < u32::from(WORKERS) {
                        self.start_web_worker(&seed);
                    }
                }
                Err(Trouble::Hopeless(error)) => {
                    debug!("no use as a web seed: {error:#}");
                    seed.useless.store(true, Ordering::Relaxed);
                }
                Err(Trouble::Passing(error)) => {
                    debug!("trouble with a web seed: {error:#}");
                    tokio::time::sleep(Duration::from_secs(5 << failures.min(6))).await;
                    failures += 1;
                }
            }
        }
        Ok(())
    }

    fn blocks_for_web_seed(
        &self,
        me: SocketAddr,
        rate: Option<f64>,
    ) -> crate::Result<Vec<ChunkInfo>> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bytes = rate.map_or(FIRST_REQUEST, |rate| (rate * SECONDS_A_REQUEST) as u64);
        let mut g = self.lock_write("blocks_for_web_seed");
        let TorrentStateLocked {
            pieces,
            file_priorities,
            ..
        } = &mut **g;
        let want = WantBlock {
            peer: me,
            due: Instant::now() + Duration::from_millis(500),
            file_priorities,
            file_infos: &self.metadata.file_infos,
            peer_has_piece: |_| true,
            copies: |piece| self.peers.copies_of(piece),
        };
        Ok(pieces
            .as_mut()
            .ok_or(Error::ChunkTrackerEmpty)?
            .next_stretch(
                want,
                || self.streams.iter_next_pieces(&self.lengths),
                bytes.clamp(u64::from(CHUNK_SIZE) * 4, LARGEST_REQUEST),
                rate.unwrap_or(500e3),
            ))
    }

    async fn fetch_from_web(
        &self,
        seed: &WebSeed,
        me: SocketAddr,
        blocks: &[ChunkInfo],
        rate: &mut Option<f64>,
    ) -> Result<(), Trouble> {
        let start_of = |block: &ChunkInfo| {
            self.lengths.piece_offset(block.piece_index) + u64::from(block.offset)
        };
        for stretch in blocks.chunk_by(|a, b| start_of(a) + u64::from(a.size) == start_of(b)) {
            let (Some(first), Some(last)) = (stretch.first(), stretch.last()) else {
                continue;
            };
            let range = start_of(first)..start_of(last) + u64::from(last.size);

            let mut blocks = stretch.iter();
            let mut block = blocks.next();
            let mut held: Vec<u8> = Vec::with_capacity(CHUNK_SIZE as usize);
            let began = Instant::now();
            let mut so_far = 0u64;
            'file: for (file, within) in files_under(&self.metadata.file_infos, range) {
                let mut body = if self.metadata.file_infos[file].attrs.padding {
                    None
                } else {
                    Some(Box::pin(self.ask_web(seed, file, within.clone()).await?))
                };
                let mut left = within.end - within.start;
                while left > 0 {
                    let bytes = match &mut body {
                        Some(body) => tokio::time::timeout(SILENCE, body.next())
                            .await
                            .context("went silent")?
                            .context("stopped short")?
                            .context("broke off")?,
                        // Filler, which nobody keeps on a server.
                        None => vec![0u8; left.min(u64::from(CHUNK_SIZE)) as usize].into(),
                    };
                    if bytes.len() as u64 > left {
                        return Err(Trouble::Hopeless(anyhow::anyhow!(
                            "sent more than was asked"
                        )));
                    }
                    left -= bytes.len() as u64;
                    let mut bytes = &bytes[..];
                    while let Some(wanted) = block
                        && !bytes.is_empty()
                    {
                        let take = bytes.len().min(wanted.size as usize - held.len());
                        held.extend_from_slice(&bytes[..take]);
                        bytes = &bytes[take..];
                        if held.len() < wanted.size as usize {
                            break;
                        }
                        so_far += held.len() as u64;
                        self.web_block(seed, me, wanted, &held).await?;
                        held.clear();
                        block = blocks.next();
                        // Others may have been quicker with what is left.
                        let g = self.lock_read("web_seed_rest");
                        let pieces = g.pieces.as_ref().context("no pieces")?;
                        if !block
                            .iter()
                            .copied()
                            .chain(blocks.clone())
                            .any(|b| pieces.is_awaited(b, me))
                        {
                            break 'file;
                        }
                    }
                }
            }
            let now = so_far as f64 / began.elapsed().as_secs_f64().max(0.001);
            *rate = Some(rate.map_or(now, |rate| rate * 0.5 + now * 0.5));
        }
        Ok(())
    }

    async fn ask_web(
        &self,
        seed: &WebSeed,
        file: usize,
        within: Range<u64>,
    ) -> Result<impl futures::Stream<Item = reqwest::Result<bytes::Bytes>> + use<>, Trouble> {
        use reqwest::{StatusCode, header};
        let hopeless = |why: String| Trouble::Hopeless(anyhow::anyhow!(why));

        let info = &self.metadata.info;
        let named = info.iter_file_details().nth(file).context("no such file")?;
        let one_file = info.info().files.is_none();
        let mut names: Vec<String> = Vec::new();
        if !one_file {
            names.extend(info.name().map(|name| name.into_owned()));
        }
        names.extend(
            named
                .filename
                .iter_components()
                .map(|part| part.into_owned()),
        );
        let url = address_of(&seed.url, one_file, &names)
            .ok_or_else(|| hopeless("not an address".into()))?;

        let client = self
            .shared
            .session
            .upgrade()
            .context("session is gone")?
            .reqwest_client
            .clone();
        let request = client
            .get(url)
            .header(
                header::RANGE,
                format!("bytes={}-{}", within.start, within.end - 1),
            )
            .header(header::ACCEPT_ENCODING, "identity")
            .send();
        let response = tokio::time::timeout(SILENCE, request)
            .await
            .context("no answer")?
            .context("could not be asked")?;
        let whole = self.metadata.file_infos[file].len;
        match response.status() {
            StatusCode::PARTIAL_CONTENT => {
                let total = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|range| range.to_str().ok()?.rsplit('/').next()?.parse::<u64>().ok());
                if total.is_some_and(|total| total != whole) {
                    return Err(hopeless(format!(
                        "its file is {total:?} bytes and not {whole}"
                    )));
                }
            }
            // All of it was asked for, so that it cannot do parts is no matter.
            StatusCode::OK
                if within == (0..whole)
                    && response
                        .content_length()
                        .is_none_or(|length| length == whole) => {}
            StatusCode::OK => return Err(hopeless("it cannot send part of a file".into())),
            status @ (StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS) => {
                return Err(Trouble::Passing(anyhow::anyhow!("it said {status}")));
            }
            status if status.is_server_error() => {
                return Err(Trouble::Passing(anyhow::anyhow!("it said {status}")));
            }
            status => return Err(hopeless(format!("it said {status}"))),
        }
        Ok(response.bytes_stream())
    }

    async fn web_block(
        &self,
        seed: &WebSeed,
        me: SocketAddr,
        block: &ChunkInfo,
        bytes: &[u8],
    ) -> Result<(), Trouble> {
        let size = NonZeroU32::new(block.size).context("an empty block")?;
        self.wait_for_allowance(size).await.context("limits")?;

        let n = bytes.len() as u64;
        seed.counters.fetched_bytes.fetch_add(n, Ordering::Relaxed);
        self.stats.fetched_bytes.fetch_add(n, Ordering::Relaxed);
        self.session_stats
            .counters
            .fetched_bytes
            .fetch_add(n, Ordering::Relaxed);

        let piece = Piece::from_data(block.piece_index.get(), block.offset, bytes);
        self.shared
            .spawner
            .block_in_place_with_semaphore(|| self.take_block(me, &seed.counters, &piece, block))
            .await
            // A piece all from here that is wrong: it is another version of the file.
            .map_err(Trouble::Hopeless)
    }
}

static WEB_WORKERS: AtomicU32 = AtomicU32::new(1);

/// The web servers a `.torrent` names, in its `url-list`: one, or a list.
pub fn web_seeds_in(torrent: &[u8]) -> Vec<Url> {
    use bencode::BencodeValue;
    let Ok(BencodeValue::Dict(fields)) = bencode::dyn_from_bytes::<buffers::ByteBuf<'_>>(torrent)
    else {
        return Vec::new();
    };
    let Some(named) = fields.get(&buffers::ByteBuf(b"url-list")) else {
        return Vec::new();
    };
    let named = match named {
        BencodeValue::List(all) => all.as_slice(),
        one => std::slice::from_ref(one),
    };
    named
        .iter()
        .filter_map(|each| match each {
            BencodeValue::Bytes(text) => {
                std::str::from_utf8(text.as_ref()).ok()?.trim().parse().ok()
            }
            _ => None,
        })
        .filter(may_be_asked)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        text.parse().unwrap()
    }

    #[test]
    fn a_file_is_where_the_protocol_says() {
        let at = |seed: &str, one: bool, names: &[&str]| {
            let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
            address_of(&url(seed), one, &names).unwrap().to_string()
        };
        assert_eq!(at("http://a.b/x.iso", true, &["y.iso"]), "http://a.b/x.iso");
        assert_eq!(
            at("http://a.b/pub/", true, &["y.iso"]),
            "http://a.b/pub/y.iso"
        );
        assert_eq!(
            at("http://a.b/pub/", false, &["t", "d", "f"]),
            "http://a.b/pub/t/d/f"
        );
        assert_eq!(
            at("http://a.b/pub", false, &["t", "f"]),
            "http://a.b/pub/t/f"
        );
        // And a name is only ever a name.
        assert_eq!(
            at("http://a.b/", false, &["t", "50% a/b?c#d"]),
            "http://a.b/t/50%25%20a%2Fb%3Fc%23d"
        );
    }

    #[test]
    fn nothing_on_this_network_is_told_to_do_anything() {
        for fine in [
            "http://a.b/x?y=1",
            "https://8.8.8.8/x",
            "http://127.0.0.1:80/x",
            "http://nas/x",
        ] {
            assert!(may_be_asked(&url(fine)), "{fine}");
        }
        for not in [
            "http://192.168.1.1/reboot?now=1",
            "http://localhost/x?y",
            "http://router/x?y",
            "http://[::1]/?a",
            "http://[::ffff:10.0.0.1]/?a",
            "ftp://a.b/x",
            "file:///c:/x",
        ] {
            assert!(!may_be_asked(&url(not)), "{not}");
        }
    }

    #[test]
    fn a_torrent_may_name_one_or_several_or_nonsense() {
        let named = |list: &str| {
            let torrent = format!("d8:announce3:abc4:infod4:name1:xe8:url-list{list}e");
            web_seeds_in(torrent.as_bytes())
                .iter()
                .map(Url::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(named("10:http://a.b"), ["http://a.b/"]);
        assert_eq!(
            named("l10:http://a.b11:https://c.d3:abci5e9:ftp://a.be"),
            ["http://a.b/", "https://c.d/"]
        );
        assert_eq!(named("0:"), [""; 0]);
        assert_eq!(web_seeds_in(b"d4:infodee"), []);
        assert_eq!(web_seeds_in(b"not a torrent"), []);
    }

    #[test]
    fn a_stretch_is_cut_where_the_files_are() {
        let file = |offset, len| FileInfo {
            relative_filename: "x".into(),
            offset_in_torrent: offset,
            piece_range: 0..1,
            attrs: Default::default(),
            len,
        };
        let files = [file(0, 10), file(10, 0), file(10, 5), file(15, 100)];
        assert_eq!(files_under(&files, 2..6), [(0, 2..6)]);
        assert_eq!(
            files_under(&files, 8..20),
            [(0, 8..10), (2, 0..5), (3, 0..5)]
        );
    }
}
