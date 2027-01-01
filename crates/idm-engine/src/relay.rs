//! A way through for programs that fetch things themselves, so that the
//! speed limits reach them.
//!
//! yt-dlp makes its own connections, and nothing that arrives on them passes
//! through this program. It can be told a rate as it starts, but not
//! afterwards, and that rate is its own: beside two other downloads under a
//! limit of one megabyte it would make two. Sent through here instead, its
//! bytes are read under the same limiter as everything else, so a limit on
//! one download, on a queue, on everything, and one changed half way through
//! all mean what they say.
//!
//! SOCKS5, because it carries any connection whole. What is inside stays
//! between yt-dlp and the site, encrypted as it was, and there is one thing
//! to implement for http and https alike. Only what the protocol needs for
//! that: connecting outwards, by name or by address.
//!
//! And as an HTTP proxy at the same address, which is the only kind ffmpeg
//! knows. yt-dlp has ffmpeg do the fetching when only part of a video is
//! wanted.
//!
//! Where the person has a proxy of their own, everything goes on from here
//! through that. Handed to yt-dlp instead, a SOCKS one was no use to ffmpeg,
//! and the limits stopped holding.
//!
//! It listens on this machine only, on a port of the system's choosing, for
//! as long as one download runs, and asks for a password made up for it.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use idm_net::limiter::{RateLimiter, Reader};
use idm_net::upstream::Upstream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

/// How much is read at a time. Small, so that under a low limit the program
/// at the other end hears something often enough not to give up.
const CHUNK: usize = 16 * 1024;

/// How long to try to reach a site.
const CONNECT: Duration = Duration::from_secs(20);

/// Stops when dropped, along with everything going through it.
pub struct Relay {
    /// The password and the port, which is what the two kinds share.
    at: String,
    brought: Arc<AtomicU64>,
    _serving: JoinSet<()>,
}

impl Relay {
    /// `via` is a proxy to send everything on through.
    pub async fn start(
        limiter: Option<Arc<RateLimiter>>,
        via: Option<Upstream>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let password = format!("{:032x}", rand::random::<u128>());
        let at = format!("idm:{password}@127.0.0.1:{port}");
        let brought = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&brought);
        let mut serving = JoinSet::new();
        serving.spawn(async move {
            let password: Arc<str> = password.into();
            let via = Arc::new(via);
            // Here, so that they end when this does.
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    taken = listener.accept() => {
                        let Ok((client, _)) = taken else { continue };
                        let (password, limiter) = (Arc::clone(&password), limiter.clone());
                        let (brought, via) = (Arc::clone(&counter), Arc::clone(&via));
                        open.spawn(async move {
                            let via = via.as_ref().as_ref();
                            if let Err(error) = serve(client, &password, via, limiter, &brought).await {
                                tracing::debug!(%error, "a relayed connection ended");
                            }
                        });
                    }
                    Some(_) = open.join_next() => {}
                }
            }
        });
        Ok(Self { at, brought, _serving: serving })
    }

    /// Where to send connections, password included.
    pub fn address(&self) -> String {
        // `h`: names are looked up at this end, as they are for every other
        // download.
        format!("socks5h://{}", self.at)
    }

    /// The same, for what only knows the other kind.
    pub fn http_address(&self) -> String {
        format!("http://{}", self.at)
    }

    /// How much has come through so far, kept up to date.
    pub fn brought(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.brought)
    }
}

fn refuse(why: &str) -> std::io::Error {
    std::io::Error::other(why.to_owned())
}

async fn serve(
    mut client: TcpStream,
    password: &str,
    via: Option<&Upstream>,
    limiter: Option<Arc<RateLimiter>>,
    brought: &AtomicU64,
) -> std::io::Result<()> {
    let mut first = [0];
    client.peek(&mut first).await?;
    let site = if first == [5] {
        by_socks(&mut client, password, via).await?
    } else {
        by_http(&mut client, password, via).await?
    };
    let _ = site.set_nodelay(true);
    let _ = client.set_nodelay(true);
    carry(client, site, limiter, brought).await
}

/// Reaches a site for whoever is asking, or says why it cannot be.
async fn reach(host: &str, port: u16, via: Option<&Upstream>) -> std::io::Result<TcpStream> {
    let reaching = async {
        match via {
            Some(proxy) => proxy.connect(host, port).await,
            None => TcpStream::connect((host, port)).await,
        }
    };
    tokio::time::timeout(CONNECT, reaching)
        .await
        .unwrap_or_else(|_| Err(refuse("the site did not answer")))
}

/// Both ways of asking an HTTP proxy: `CONNECT`, for a line that is then left
/// alone, and an ordinary request with the whole address in it.
async fn by_http(
    client: &mut TcpStream,
    password: &str,
    via: Option<&Upstream>,
) -> std::io::Result<TcpStream> {
    /// More than any browser sends.
    const MOST: usize = 64 * 1024;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        // One at a time, so nothing of what follows is taken with it. It is
        // read once, and comes from this machine.
        head.extend(read::<1>(client).await?);
        if head.len() > MOST {
            return Err(refuse("a request without an end"));
        }
    }
    let head = String::from_utf8(head).map_err(|_| refuse("a request that is not text"))?;
    let mut lines = head.split("\r\n").filter(|line| !line.is_empty());
    let asked = lines.next().unwrap_or_default();
    let (ours, theirs): (Vec<&str>, Vec<&str>) =
        lines.partition(|line| line.to_ascii_lowercase().starts_with("proxy-"));

    let signed_in = ours.iter().any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization")
                && value.trim()
                    == format!(
                        "Basic {}",
                        idm_net::auth::base64(format!("idm:{password}").as_bytes())
                    )
        })
    });
    if !signed_in {
        // ffmpeg does not offer a password until it is asked for one.
        client
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                  Proxy-Authenticate: Basic realm=\"DivinePulse\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        return Err(refuse("it did not sign in"));
    }

    let mut words = asked.split(' ');
    let (Some(method), Some(target), Some(version)) = (words.next(), words.next(), words.next())
    else {
        return Err(refuse("a request that is not one"));
    };
    let tunnel = method == "CONNECT";
    let url = if tunnel { format!("https://{target}") } else { target.to_owned() };
    let url = idm_net::Url::parse(&url).map_err(|_| refuse("not an address"))?;
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return Err(refuse("not an address"));
    };
    // One that fetches such addresses itself is asked to, in the words it was
    // asked in here.
    let whole = via.filter(|proxy| !tunnel && proxy.fetches_plain_addresses());
    let reached = match whole {
        Some(proxy) => proxy.dial().await,
        None => reach(host.trim_matches(['[', ']']), port, via).await,
    };
    let mut site = match reached {
        Ok(site) => site,
        Err(error) => {
            client
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            return Err(error);
        }
    };
    if tunnel {
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
        return Ok(site);
    }
    // One request a connection. The next might be for another site, and
    // nothing after this one is looked at.
    let path = match (whole, url.query()) {
        (Some(_), _) => target.to_owned(),
        (None, Some(query)) => format!("{}?{query}", url.path()),
        (None, None) => url.path().to_owned(),
    };
    let mut request = format!("{method} {path} {version}\r\n");
    if let Some(proxy) = whole {
        request.push_str(&proxy.signature());
    }
    for line in theirs {
        let name = line.split(':').next().unwrap_or_default();
        if !name.eq_ignore_ascii_case("connection") {
            request.push_str(line);
            request.push_str("\r\n");
        }
    }
    request.push_str("Connection: close\r\n\r\n");
    site.write_all(request.as_bytes()).await?;
    Ok(site)
}

async fn by_socks(
    client: &mut TcpStream,
    password: &str,
    via: Option<&Upstream>,
) -> std::io::Result<TcpStream> {
    // Which ways of signing in it knows. Only the one with a password will do.
    let [version, ways] = read(client).await?;
    let mut offered = vec![0; usize::from(ways)];
    client.read_exact(&mut offered).await?;
    if version != 5 || !offered.contains(&2) {
        client.write_all(&[5, 0xff]).await?;
        return Err(refuse("it would not sign in"));
    }
    client.write_all(&[5, 2]).await?;

    let [_, length] = read(client).await?;
    client.read_exact(&mut vec![0; usize::from(length)]).await?;
    let [length] = read(client).await?;
    let mut given = vec![0; usize::from(length)];
    client.read_exact(&mut given).await?;
    if given != password.as_bytes() {
        client.write_all(&[1, 1]).await?;
        return Err(refuse("wrong password"));
    }
    client.write_all(&[1, 0]).await?;

    let [_, command, _, kind] = read(client).await?;
    let host = match kind {
        1 => Ipv4Addr::from(read::<4>(client).await?).to_string(),
        4 => Ipv6Addr::from(read::<16>(client).await?).to_string(),
        3 => {
            let [length] = read(client).await?;
            let mut name = vec![0; usize::from(length)];
            client.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| refuse("a name that is not text"))?
        }
        _ => return Err(refuse("an address of no known kind")),
    };
    let port = u16::from_be_bytes(read(client).await?);
    // Every reply has an address in it, and nobody reads this one.
    let reply = |code: u8| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    if command != 1 {
        client.write_all(&reply(7)).await?;
        return Err(refuse("asked for something other than a connection"));
    }

    match reach(&host, port, via).await {
        Ok(site) => {
            client.write_all(&reply(0)).await?;
            Ok(site)
        }
        Err(error) => {
            client.write_all(&reply(if is_refusal(&error) { 5 } else { 4 })).await?;
            Err(error)
        }
    }
}

/// Both directions, until each has said it is done.
async fn carry(
    mut client: TcpStream,
    mut site: TcpStream,
    limiter: Option<Arc<RateLimiter>>,
    brought: &AtomicU64,
) -> std::io::Result<()> {
    let (mut from_site, mut to_site) = site.split();
    let (mut from_client, mut to_client) = client.split();
    let asking = async {
        tokio::io::copy(&mut from_client, &mut to_site).await?;
        to_site.shutdown().await
    };
    let answering = async {
        let mut allowance = Reader::new(limiter);
        let mut buffer = vec![0; CHUNK];
        loop {
            let read = from_site.read(&mut buffer).await?;
            if read == 0 {
                return to_client.shutdown().await;
            }
            to_client.write_all(&buffer[..read]).await?;
            brought.fetch_add(read as u64, Ordering::Relaxed);
            // Between reads, for the reason every other reader does it there:
            // it is the site that is slowed, not what it has already sent.
            allowance.took(read).await;
        }
    };
    tokio::try_join!(asking, answering).map(|_| ())
}

fn is_refusal(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ConnectionRefused
}

async fn read<const N: usize>(from: &mut TcpStream) -> std::io::Result<[u8; N]> {
    let mut bytes = [0; N];
    from.read_exact(&mut bytes).await?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A site that sends `bytes` of body to anybody who asks.
    async fn site(bytes: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut visitor, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut asked = [0; 2048];
                    let _ = visitor.read(&mut asked).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {bytes}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = visitor.write_all(head.as_bytes()).await;
                    let _ = visitor.write_all(&vec![7; bytes]).await;
                });
            }
        });
        format!("http://localhost:{}/", address.port())
    }

    async fn through(proxy: &str, url: &str) -> reqwest::Result<usize> {
        let client =
            reqwest::Client::builder().no_proxy().proxy(reqwest::Proxy::all(proxy)?).build()?;
        Ok(client.get(url).send().await?.bytes().await?.len())
    }

    #[tokio::test]
    async fn what_goes_through_it_arrives_whole_and_is_held_to_the_limit() {
        let url = site(600_000).await;
        let limiter = Arc::new(RateLimiter::new(400_000));
        let relay = Relay::start(Some(Arc::clone(&limiter)), None).await.unwrap();

        let started = Instant::now();
        assert_eq!(through(&relay.address(), &url).await.unwrap(), 600_000);
        let took = started.elapsed().as_secs_f64();
        assert!((1.0..4.0).contains(&took), "600 KB at 400 KB/s took {took:.2}s");
        assert!(limiter.passed() >= 600_000);
    }

    #[tokio::test]
    async fn a_limit_set_half_way_through_takes_hold() {
        let url = site(80_000_000).await;
        let limiter = Arc::new(RateLimiter::new(0));
        let relay = Relay::start(Some(Arc::clone(&limiter)), None).await.unwrap();
        let address = relay.address();
        let going = tokio::spawn(async move { through(&address, &url).await });
        while limiter.passed() == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        limiter.set_rate(100_000);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let before = limiter.passed();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let moved = limiter.passed() - before;
        assert!(moved < 250_000, "{moved} bytes in a second at 100 KB/s");

        drop(relay);
        assert!(going.await.unwrap().is_err(), "and nothing outlives the download");
    }

    #[tokio::test]
    async fn it_goes_on_through_the_persons_own_proxy() {
        // One relay standing in for theirs, which speaks both kinds and will
        // not serve anybody without the password.
        let url = site(50_000).await;
        let theirs = Relay::start(None, None).await.unwrap();
        for address in [theirs.address(), theirs.http_address()] {
            let (scheme, rest) = address.split_once("://").unwrap();
            let (login, at) = rest.split_once('@').unwrap();
            let (name, password) = login.split_once(':').unwrap();
            let bare = format!("{scheme}://{at}");
            let login = idm_net::auth::HttpCredential::new(name, password);

            let before = theirs.brought().load(Ordering::Relaxed);
            let via = Upstream::parse(&bare, Some(login));
            assert!(via.is_some());
            let ours = Relay::start(None, via).await.unwrap();
            for way in [ours.address(), ours.http_address()] {
                assert_eq!(through(&way, &url).await.unwrap(), 50_000, "{way} by {scheme}");
            }
            let went = theirs.brought().load(Ordering::Relaxed) - before;
            assert!(went >= 100_000, "{went} bytes went by {scheme}");

            // Without it there is no way round: not straight out instead.
            let ours = Relay::start(None, Upstream::parse(&bare, None)).await.unwrap();
            assert!(through(&ours.address(), &url).await.is_err(), "{scheme}");
        }
    }

    #[tokio::test]
    async fn nobody_else_on_this_machine_can_use_it() {
        let url = site(10).await;
        let relay = Relay::start(None, None).await.unwrap();
        let address = relay.address();
        let port = address.rsplit(':').next().unwrap();
        for address in
            [format!("socks5h://127.0.0.1:{port}"), format!("socks5h://idm:guess@127.0.0.1:{port}")]
        {
            assert!(through(&address, &url).await.is_err(), "{address}");
        }
        assert_eq!(through(&relay.address(), &url).await.unwrap(), 10);
        // The other kind answers in words, with nothing of the site's.
        for address in
            [format!("http://127.0.0.1:{port}"), format!("http://idm:guess@127.0.0.1:{port}")]
        {
            assert_eq!(through(&address, &url).await.unwrap(), 0, "{address}");
        }
    }

    #[tokio::test]
    async fn it_is_an_http_proxy_as_well_and_counts_what_it_brings() {
        let url = site(300_000).await;
        let limiter = Arc::new(RateLimiter::new(0));
        let relay = Relay::start(Some(Arc::clone(&limiter)), None).await.unwrap();
        assert_eq!(through(&relay.http_address(), &url).await.unwrap(), 300_000);
        assert!(relay.brought().load(Ordering::Relaxed) >= 300_000);
        assert!(limiter.passed() >= 300_000, "held to the limits like anything else");

        // And the way an https address is reached: a line that is left alone.
        let mut line = TcpStream::connect(relay.at.rsplit('@').next().unwrap()).await.unwrap();
        let password = relay.at.split('@').next().unwrap();
        let to = url.trim_start_matches("http://").trim_end_matches('/');
        let ask = format!(
            "CONNECT {to} HTTP/1.1\r\nProxy-Authorization: Basic {}\r\n\r\n",
            idm_net::auth::base64(password.as_bytes())
        );
        line.write_all(ask.as_bytes()).await.unwrap();
        let mut answer = [0; 12];
        line.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 200");
        line.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut rest = Vec::new();
        line.read_to_end(&mut rest).await.unwrap();
        assert!(rest.len() > 300_000, "{}", rest.len());
    }
}
