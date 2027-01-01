//! Reaching a site through somebody's own proxy, one connection at a time.
//!
//! The HTTP client does this for every ordinary download. This is for the
//! connections that are not its own: the ones carried for yt-dlp and ffmpeg.
//! ffmpeg knows only HTTP proxies and yt-dlp does not count what it fetches,
//! so both are pointed at this program, and this is how it goes on from here.

use std::io;
use std::net::{IpAddr, SocketAddr};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::auth::{HttpCredential, base64};

/// A proxy that connections are sent on to.
#[derive(Debug, Clone)]
pub struct Upstream {
    kind: Kind,
    host: String,
    port: u16,
    login: Option<HttpCredential>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Http,
    /// Whether names are looked up at the far end, as `socks5h` asks.
    Socks {
        far_names: bool,
    },
}

fn refuse(why: impl Into<String>) -> io::Error {
    io::Error::other(why.into())
}

impl Upstream {
    /// `None` for a kind this does not speak, which is one reached over TLS.
    pub fn parse(address: &str, login: Option<HttpCredential>) -> Option<Self> {
        let url = reqwest::Url::parse(address).ok()?;
        let (kind, usual) = match url.scheme() {
            "http" => (Kind::Http, 80),
            "socks5" => (Kind::Socks { far_names: false }, 1080),
            "socks5h" => (Kind::Socks { far_names: true }, 1080),
            _ => return None,
        };
        let host = url.host_str()?.trim_matches(['[', ']']).to_owned();
        Some(Self { kind, host, port: url.port().unwrap_or(usual), login })
    }

    /// A line to a site, as if it had been reached directly.
    pub async fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let mut line = self.dial().await?;
        match self.kind {
            Kind::Http => self.tunnel(&mut line, host, port).await?,
            Kind::Socks { far_names } => self.greet(&mut line, host, port, far_names).await?,
        }
        Ok(line)
    }

    /// A line to the proxy itself.
    pub async fn dial(&self) -> io::Result<TcpStream> {
        TcpStream::connect((self.host.as_str(), self.port)).await
    }

    /// Whether an address that is not `https` is better asked for whole.
    ///
    /// An HTTP proxy will fetch one itself. Many will not open a line to
    /// port 80, having no reason to think it is what it says.
    pub fn fetches_plain_addresses(&self) -> bool {
        self.kind == Kind::Http
    }

    /// The header that signs in to an HTTP proxy, line ending included.
    pub fn signature(&self) -> String {
        self.login.as_ref().map_or_else(String::new, |login| {
            let pair = format!("{}:{}", login.username, login.password());
            format!("Proxy-Authorization: Basic {}\r\n", base64(pair.as_bytes()))
        })
    }

    async fn tunnel(&self, line: &mut TcpStream, host: &str, port: u16) -> io::Result<()> {
        /// More than any proxy has to say about it.
        const MOST: usize = 16 * 1024;
        let to =
            if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let ask = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n{}\r\n", self.signature());
        line.write_all(ask.as_bytes()).await?;

        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            // One at a time, so that nothing the site says is taken with it.
            head.push(line.read_u8().await?);
            if head.len() > MOST {
                return Err(refuse("the proxy gave an answer without an end"));
            }
        }
        let status = String::from_utf8_lossy(&head);
        match status.split(' ').nth(1) {
            Some("200") => Ok(()),
            Some("407") => Err(refuse("the proxy wants a name and password")),
            other => Err(refuse(format!("the proxy answered {}", other.unwrap_or("nonsense")))),
        }
    }

    async fn greet(
        &self,
        line: &mut TcpStream,
        host: &str,
        port: u16,
        far_names: bool,
    ) -> io::Result<()> {
        let mut address: Option<IpAddr> = host.parse().ok();
        if address.is_none() && !far_names {
            let found = tokio::net::lookup_host((host, port)).await?;
            address = found.map(|at: SocketAddr| at.ip()).next();
        }

        // Without a password, and with one where there is one.
        let ways: &[u8] = if self.login.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
        line.write_all(ways).await?;
        let mut answer = [0; 2];
        line.read_exact(&mut answer).await?;
        match (answer, &self.login) {
            ([5, 0], _) => {}
            ([5, 2], Some(login)) => {
                let mut ask = vec![1];
                for part in [login.username.as_str(), login.password()] {
                    ask.push(short(part)?);
                    ask.extend(part.as_bytes());
                }
                line.write_all(&ask).await?;
                line.read_exact(&mut answer).await?;
                if answer[1] != 0 {
                    return Err(refuse("the proxy did not accept the name or password"));
                }
            }
            _ => return Err(refuse("the proxy wants a name and password")),
        }

        let mut ask = vec![5, 1, 0];
        match address {
            Some(IpAddr::V4(at)) => {
                ask.push(1);
                ask.extend(at.octets());
            }
            Some(IpAddr::V6(at)) => {
                ask.push(4);
                ask.extend(at.octets());
            }
            None => {
                ask.extend([3, short(host)?]);
                ask.extend(host.as_bytes());
            }
        }
        ask.extend(port.to_be_bytes());
        line.write_all(&ask).await?;

        let mut head = [0; 4];
        line.read_exact(&mut head).await?;
        if head[1] != 0 {
            return Err(match head[1] {
                5 => io::Error::new(io::ErrorKind::ConnectionRefused, "the site refused"),
                code => refuse(format!("the proxy could not reach the site ({code})")),
            });
        }
        // Where it connected from, which has to be read past.
        let left = match head[3] {
            1 => 4,
            4 => 16,
            3 => usize::from(line.read_u8().await?),
            _ => return Err(refuse("the proxy gave an address of no known kind")),
        };
        line.read_exact(&mut vec![0; left + 2]).await?;
        Ok(())
    }
}

/// How long something is, where one byte is all there is to say it in.
fn short(text: &str) -> io::Result<u8> {
    u8::try_from(text.len()).map_err(|_| refuse("too long for a proxy of this kind"))
}
