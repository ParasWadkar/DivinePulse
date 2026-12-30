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
//! It listens on this machine only, on a port of the system's choosing, for
//! as long as one download runs, and asks for a password made up for it.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use idm_net::limiter::{RateLimiter, Reader};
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
    address: String,
    _serving: JoinSet<()>,
}

impl Relay {
    pub async fn start(limiter: Option<Arc<RateLimiter>>) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let password = format!("{:032x}", rand::random::<u128>());
        // `h`: names are looked up at this end, as they are for every other
        // download.
        let address = format!("socks5h://idm:{password}@127.0.0.1:{port}");
        let mut serving = JoinSet::new();
        serving.spawn(async move {
            let password: Arc<str> = password.into();
            // Here, so that they end when this does.
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    taken = listener.accept() => {
                        let Ok((client, _)) = taken else { continue };
                        let (password, limiter) = (Arc::clone(&password), limiter.clone());
                        open.spawn(async move {
                            if let Err(error) = serve(client, &password, limiter).await {
                                tracing::debug!(%error, "a relayed connection ended");
                            }
                        });
                    }
                    Some(_) = open.join_next() => {}
                }
            }
        });
        Ok(Self { address, _serving: serving })
    }

    /// Where to send connections, password included.
    pub fn address(&self) -> &str {
        &self.address
    }
}

fn refuse(why: &str) -> std::io::Error {
    std::io::Error::other(why.to_owned())
}

async fn serve(
    mut client: TcpStream,
    password: &str,
    limiter: Option<Arc<RateLimiter>>,
) -> std::io::Result<()> {
    // Which ways of signing in it knows. Only the one with a password will do.
    let [version, ways] = read(&mut client).await?;
    let mut offered = vec![0; usize::from(ways)];
    client.read_exact(&mut offered).await?;
    if version != 5 || !offered.contains(&2) {
        client.write_all(&[5, 0xff]).await?;
        return Err(refuse("it would not sign in"));
    }
    client.write_all(&[5, 2]).await?;

    let [_, length] = read(&mut client).await?;
    client.read_exact(&mut vec![0; usize::from(length)]).await?;
    let [length] = read(&mut client).await?;
    let mut given = vec![0; usize::from(length)];
    client.read_exact(&mut given).await?;
    if given != password.as_bytes() {
        client.write_all(&[1, 1]).await?;
        return Err(refuse("wrong password"));
    }
    client.write_all(&[1, 0]).await?;

    let [_, command, _, kind] = read(&mut client).await?;
    let host = match kind {
        1 => Ipv4Addr::from(read::<4>(&mut client).await?).to_string(),
        4 => Ipv6Addr::from(read::<16>(&mut client).await?).to_string(),
        3 => {
            let [length] = read(&mut client).await?;
            let mut name = vec![0; usize::from(length)];
            client.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| refuse("a name that is not text"))?
        }
        _ => return Err(refuse("an address of no known kind")),
    };
    let port = u16::from_be_bytes(read(&mut client).await?);
    // Every reply has an address in it, and nobody reads this one.
    let reply = |code: u8| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    if command != 1 {
        client.write_all(&reply(7)).await?;
        return Err(refuse("asked for something other than a connection"));
    }

    let reached = tokio::time::timeout(CONNECT, TcpStream::connect((host.as_str(), port))).await;
    let mut site = match reached {
        Ok(Ok(site)) => site,
        Ok(Err(error)) => {
            client.write_all(&reply(if is_refusal(&error) { 5 } else { 4 })).await?;
            return Err(error);
        }
        Err(_) => {
            client.write_all(&reply(4)).await?;
            return Err(refuse("the site did not answer"));
        }
    };
    let _ = site.set_nodelay(true);
    let _ = client.set_nodelay(true);
    client.write_all(&reply(0)).await?;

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
        let relay = Relay::start(Some(Arc::clone(&limiter))).await.unwrap();

        let started = Instant::now();
        assert_eq!(through(relay.address(), &url).await.unwrap(), 600_000);
        let took = started.elapsed().as_secs_f64();
        assert!((1.0..4.0).contains(&took), "600 KB at 400 KB/s took {took:.2}s");
        assert!(limiter.passed() >= 600_000);
    }

    #[tokio::test]
    async fn a_limit_set_half_way_through_takes_hold() {
        let url = site(80_000_000).await;
        let limiter = Arc::new(RateLimiter::new(0));
        let relay = Relay::start(Some(Arc::clone(&limiter))).await.unwrap();
        let address = relay.address().to_owned();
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
    async fn nobody_else_on_this_machine_can_use_it() {
        let url = site(10).await;
        let relay = Relay::start(None).await.unwrap();
        let port = relay.address().rsplit(':').next().unwrap();
        for address in
            [format!("socks5h://127.0.0.1:{port}"), format!("socks5h://idm:guess@127.0.0.1:{port}")]
        {
            assert!(through(&address, &url).await.is_err(), "{address}");
        }
        assert_eq!(through(relay.address(), &url).await.unwrap(), 10);
    }
}
