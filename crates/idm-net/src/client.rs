//! HTTP clients, tuned, and the lane topology that makes concurrency real.
//!
//! # Two defaults that silently cost most of your bandwidth
//!
//! **The HTTP/2 stream window.** hyper's initial stream window is 64 KiB. A
//! single stream can therefore have at most 64 KiB in flight, which at a 20 ms
//! round trip caps it near 3 MB/s — about a fortieth of a gigabit link — no
//! matter how fast either end is. Nothing reports this; the download is just
//! inexplicably slow on an h2 origin. Both the stream and connection windows
//! are raised here, with adaptive sizing on top.
//!
//! **One client is one connection.** `reqwest` pools per
//! `(scheme, host, port)`, and there is no per-request escape hatch. So asking
//! one `Client` for sixteen concurrent range requests against an h2 origin
//! gives sixteen *streams over a single TCP connection*: one congestion
//! window, one loss-recovery timeline, one flow's share of a shaped path.
//! Multiplexing buys cheap cancellation and zero handshakes — both valuable
//! for work stealing — but it does not buy bandwidth.
//!
//! Genuinely independent flows need genuinely separate clients, which is what
//! a [`LanePool`] is. The recommended shape against an h2 origin is a handful
//! of lanes with several streams each, rather than one lane with many streams
//! or many lanes with one each.
//!
//! # Content coding is disabled on purpose
//!
//! The `gzip`/`brotli`/`deflate`/`zstd` features are deliberately not enabled
//! in `Cargo.toml`, and `Accept-Encoding: identity` is sent explicitly. A
//! content coding on a *ranged* response means the byte offsets address the
//! encoded entity, so every offset the scheduler computes would refer to the
//! wrong place — and transparent decoding would hide that completely.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::edges::{self, Lookup, Reach};
use crate::opening::{StartAt, Watched};
use reqwest::header::{ACCEPT_ENCODING, HeaderMap, HeaderValue};
use reqwest::{Client, ClientBuilder};

/// Identifies one independent connection lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LaneId(pub u16);

impl std::fmt::Display for LaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lane{}", self.0)
    }
}

/// Where requests go on their way out.
///
/// Worth being explicit about, because the default is not "straight out".
/// `reqwest` reads `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` from the
/// environment unless told not to, so a machine with those set was already
/// being proxied by this app with nothing anywhere saying so. Naming the
/// three possibilities means that behaviour is a choice rather than a
/// surprise, and that "no proxy" is something a user can actually ask for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProxyMode {
    /// Whatever the environment says, which is what happens unasked.
    #[default]
    System,
    /// Straight out, whatever the environment says.
    Direct,
    /// Through this one, whatever the environment says.
    Manual(String),
}

impl ProxyMode {
    /// Whether this mode sends requests through a proxy we chose.
    ///
    /// Asked by the lane topology: pinning lanes to resolved edge addresses
    /// is pointless once a proxy is doing the resolving, since every lane
    /// then opens to the same proxy whatever address it was given.
    pub fn is_manual(&self) -> bool {
        matches!(self, Self::Manual(_))
    }
}

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub user_agent: String,
    /// Concurrent requests allowed per lane. Against h2 these become streams
    /// on one connection, which is why lanes exist at all.
    pub streams_per_lane: usize,
    pub connect_timeout: Duration,
    /// Whole-request ceiling. Generous, because a segment of a large file over
    /// a slow link is legitimately slow.
    pub request_timeout: Duration,
    /// Per-stream in-flight window. The default 64 KiB is the trap described
    /// in the module docs.
    pub h2_stream_window: u32,
    pub h2_connection_window: u32,
    pub h2_max_frame_size: u32,
    pub h2_keep_alive: Duration,
    /// Let hyper size the window from the measured bandwidth-delay product.
    ///
    /// Exposed so its contribution can be separated from the initial window's.
    /// Measurement suggests this, not the initial value, is what actually
    /// lifts single-stream throughput on a high-latency path.
    pub h2_adaptive_window: bool,

    /// Fetch over HTTP/3 rather than over TCP.
    ///
    /// Off unless asked for, and the reasons are different from the usual
    /// caution about new protocols. reqwest's HTTP/3 is behind an unstable
    /// cfg (see `.cargo/config.toml`), so the surface it rests on may change
    /// in a patch release. And a client built this way is HTTP/3 *only* --
    /// reqwest offers prior-knowledge h3, not negotiation -- so a host that
    /// does not speak it fails rather than falling back, which is why the
    /// decision is made per host by racing the two and remembering what won
    /// rather than by switching this on globally and hoping.
    pub http3: bool,
    /// The h3 equivalents of the h2 windows above, and they matter for the
    /// same reason: a default per-stream window measured in tens of
    /// kilobytes caps a single stream well below link rate on any path with
    /// real latency. QUIC has both a stream window and a connection window,
    /// the same two-level shape as h2.
    pub h3_stream_window: u64,
    pub h3_connection_window: u64,
    pub h3_send_window: u64,
    /// Use BBR instead of QUIC's default CUBIC.
    ///
    /// Bulk transfer over a link with any loss on it is the case BBR was
    /// built for, and it is the case this program is for. CUBIC reads loss
    /// as congestion, which on a lossy-but-fast path means repeatedly
    /// halving a window that was not too large.
    pub h3_congestion_bbr: bool,

    pub pool_idle_timeout: Duration,
    pub proxy: ProxyMode,
    /// A saved password for this host, and what it has learned about how
    /// the host wants to be asked.
    ///
    /// An `Arc` because every lane needs the same one: a Digest nonce count
    /// must be unique per nonce, and the lanes send concurrently. One per
    /// lane would hand out repeats and a correct server would start
    /// refusing them, intermittently and only under load.
    pub auth: Option<std::sync::Arc<crate::auth::AuthState>>,
    /// A password for the proxy itself, which is not the same thing as a
    /// password for the site being downloaded from.
    ///
    /// Basic only. reqwest sets `Proxy-Authorization` when it opens the
    /// tunnel, which is before any 407 could be read, so there is no point
    /// at which a Digest nonce could be obtained and answered. A proxy that
    /// insists on Digest is reported rather than silently retried.
    pub proxy_auth: Option<crate::auth::HttpCredential>,
    /// The address on this machine to connect from, which decides the line it
    /// goes down where there are several. Nobody in particular otherwise.
    pub from: Option<IpAddr>,
    /// Where every host is said to be, instead of asking DNS. For tests: there
    /// is no other way to have a server with an address that does not work.
    pub addresses: Option<Arc<[SocketAddr]>>,
    /// Speak HTTP/2 without agreeing on it first. For tests as well: that is
    /// agreed on inside TLS, which a test server does without.
    pub http2_unasked: bool,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            user_agent: concat!("DivinePulse/", env!("CARGO_PKG_VERSION")).to_owned(),
            streams_per_lane: 4,
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(3600),
            h2_stream_window: 8 << 20,
            h2_connection_window: 32 << 20,
            h2_max_frame_size: 1 << 18,
            h2_keep_alive: Duration::from_secs(20),
            h2_adaptive_window: true,
            http3: false,
            // Matched to the h2 figures above rather than chosen separately:
            // the bandwidth-delay product a window has to cover does not
            // depend on which transport carries it.
            h3_stream_window: 8 << 20,
            h3_connection_window: 32 << 20,
            h3_send_window: 8 << 20,
            h3_congestion_bbr: true,
            pool_idle_timeout: Duration::from_secs(90),
            proxy: ProxyMode::default(),
            auth: None,
            proxy_auth: None,
            from: None,
            addresses: None,
            http2_unasked: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("building the HTTP client failed: {0}")]
    Build(#[source] reqwest::Error),
    #[error("resolving {host}:{port} failed: {source}")]
    Resolve {
        host: String,
        port: u16,
        #[source]
        source: std::io::Error,
    },
    #[error("{host} resolved to no addresses")]
    NoAddresses { host: String },
    #[error("{address} is not a usable proxy address: {source}")]
    Proxy {
        address: String,
        #[source]
        source: reqwest::Error,
    },
}

/// Tags a request with HTTP/3 when that is what this download should use.
///
/// This, and not anything on the client builder, is what actually puts a
/// request on QUIC -- which took measuring to establish, because reqwest's
/// `ClientBuilder::http3_prior_knowledge` is documented as "Only use
/// HTTP/3" and does nothing of the kind. Measured against a host
/// advertising `alt-svc: h3=":443"`:
///
/// | Client | Response |
/// |---|---|
/// | plain | HTTP/2.0 |
/// | `http3_prior_knowledge` | **HTTP/1.1** |
/// | `http3_prior_knowledge` + `no_proxy` | **HTTP/1.1** |
/// | `.version(HTTP_3)` on the request | HTTP/3.0 |
///
/// So the builder flag is worse than useless on its own: it drops h2 from
/// the ALPN list without routing anything to QUIC, and leaves the request
/// on HTTP/1.1 -- a downgrade, obtained by asking for an upgrade. The
/// request-level version works with the ordinary client, the system proxy
/// still set, and no prior-knowledge flag at all.
///
/// That it works on the ordinary client is what makes the rest simple:
/// there is no separate HTTP/3 client, no second lane pool, and falling
/// back is just the same request without this call.
///
/// `crates/idm-net/src/bin/h3-probe.rs` is the diagnostic that produced
/// the table, kept so the next person can re-run it rather than re-reason
/// about it.
pub fn request_version(request: reqwest::RequestBuilder, http3: bool) -> reqwest::RequestBuilder {
    if http3 { request.version(reqwest::Version::HTTP_3) } else { request }
}

/// What a lane's requests are for, which determines redirect handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Resolving the user's URL to its final location once, up front.
    Resolver,
    /// Fetching byte ranges from the already-resolved URL.
    Segment,
}

fn base_builder(config: &HttpConfig, role: Role) -> Result<ClientBuilder, ClientError> {
    let mut headers = HeaderMap::new();
    // Belt and braces alongside the disabled features: this also tells the
    // server not to encode, rather than merely declining to decode.
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

    let builder = Client::builder()
        .user_agent(config.user_agent.clone())
        .default_headers(headers)
        // Raise the h2 windows well above hyper's 64 KiB default, then let
        // adaptive sizing tune from there.
        .http2_adaptive_window(config.h2_adaptive_window)
        .http2_initial_stream_window_size(config.h2_stream_window)
        .http2_initial_connection_window_size(config.h2_connection_window)
        .http2_max_frame_size(config.h2_max_frame_size)
        .http2_keep_alive_interval(config.h2_keep_alive)
        // Range requests are a stream of small-ish reads whose latency matters
        // for the rate estimate, so do not let Nagle batch them.
        .tcp_nodelay(true)
        // NOTE: SO_RCVBUF is deliberately left alone. Setting it manually
        // disables Windows receive-window autotuning and caps throughput
        // *below* link rate -- the opposite of the intent.
        .pool_idle_timeout(config.pool_idle_timeout)
        .pool_max_idle_per_host(config.streams_per_lane)
        .connect_timeout(config.connect_timeout)
        .timeout(config.request_timeout)
        .local_address(config.from);

    // QUIC tuning, applied always rather than only when HTTP/3 is wanted.
    //
    // These configure an endpoint that is simply unused by a request that
    // does not ask for HTTP/3, so there is nothing to gate: one client
    // serves both transports, and which one a request takes is decided per
    // request. See `request_version`, which is where the deciding happens
    // and which documents why it is not done here.
    let builder = builder
        .http3_stream_receive_window(config.h3_stream_window)
        .http3_conn_receive_window(config.h3_connection_window)
        .http3_send_window(config.h3_send_window);
    let builder = if config.h3_congestion_bbr { builder.http3_congestion_bbr() } else { builder };

    let builder = if config.http2_unasked { builder.http2_prior_knowledge() } else { builder };

    let builder = match role {
        // Follow redirects once, to learn where the file really lives.
        Role::Resolver => builder.redirect(reqwest::redirect::Policy::limited(10)),
        // Segment requests go to the already-pinned URL. A redirect here would
        // mean the server moved the resource mid-download, which must surface
        // as a validator problem rather than be followed silently.
        Role::Segment => builder.redirect(reqwest::redirect::Policy::none()),
    };

    through_proxy(builder, config)
}

/// Sends what a client asks for the way the settings say.
pub(crate) fn through_proxy(
    builder: ClientBuilder,
    config: &HttpConfig,
) -> Result<ClientBuilder, ClientError> {
    Ok(match &config.proxy {
        ProxyMode::System => builder,
        ProxyMode::Direct => builder.no_proxy(),
        // `no_proxy` first, then the one we were given. Adding a proxy is
        // additive in reqwest, so without clearing the environment's first
        // the result would depend on what happened to be set.
        ProxyMode::Manual(address) => {
            let mut proxy = reqwest::Proxy::all(address)
                .map_err(|source| ClientError::Proxy { address: address.clone(), source })?;
            // Only ever on the proxy. This is a different secret from the
            // one the site may want, and reqwest keeps it to the
            // `Proxy-Authorization` header rather than letting it reach the
            // origin -- which matters, because a proxy password sent to
            // every host downloaded through it would be a quiet leak.
            if let Some(credential) = &config.proxy_auth {
                proxy = proxy.basic_auth(&credential.username, credential.password());
            }
            builder.no_proxy().proxy(proxy)
        }
    })
}

/// A client that follows redirects, used once to resolve the user's URL.
pub fn redirect_resolver(config: &HttpConfig) -> Result<Client, ClientError> {
    Ok(prober(config, StartAt::default())?.0)
}

/// The same, watched, and starting from an address of its own: for asking again
/// when the first does not answer.
pub(crate) fn prober(config: &HttpConfig, from: StartAt) -> Result<Watched, ClientError> {
    watched(base_builder(config, Role::Resolver)?, config, from)
}

/// Builds a client that says how it is getting on with being connected.
pub(crate) fn watched(
    builder: ClientBuilder,
    config: &HttpConfig,
    from: StartAt,
) -> Result<Watched, ClientError> {
    let reach = Reach::default();
    let lookup = Lookup::new(from, config.addresses.clone());
    let client = builder
        .connector_layer(reach.clone())
        .dns_resolver(lookup.clone())
        .build()
        .map_err(ClientError::Build)?;
    Ok((client, reach, lookup))
}

/// One independent connection lane.
#[derive(Debug, Clone)]
pub struct Lane {
    pub id: LaneId,
    client: Client,
    pinned: Option<IpAddr>,
    reach: Reach,
}

impl Lane {
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The edge address this lane is pinned to, if any.
    pub fn pinned_ip(&self) -> Option<IpAddr> {
        self.pinned
    }
}

/// A set of independent lanes, handed out round-robin.
#[derive(Debug)]
pub struct LanePool {
    lanes: Vec<Lane>,
    cursor: AtomicUsize,
    config: HttpConfig,
    /// Where lanes may be sent, when they are sent anywhere in particular.
    edges: Option<Edges>,
}

#[derive(Debug)]
struct Edges {
    host: String,
    addresses: Vec<SocketAddr>,
}

/// How long the slowest lane may take to connect, against the quickest.
///
/// The addresses of one host are as a rule about equally far away, and being
/// wrong costs a handshake with one of the others.
const SLOWEST_TO_CONNECT: u32 = 4;
const SOONEST_TO_GIVE_UP: Duration = Duration::from_millis(500);

/// And how much longer than it, at the most. On a machine too busy to get round
/// to things every connection takes a second, and four times that is a long
/// time to wait for somebody who is not there.
const LONGEST_BEHIND: Duration = Duration::from_millis(1500);

impl LanePool {
    /// Builds `count` lanes with no address pinning.
    pub fn new(config: &HttpConfig, count: u16) -> Result<Self, ClientError> {
        Self::build(config, count, None)
    }

    /// Builds lanes pinned to distinct resolved addresses where possible.
    ///
    /// A CDN hostname usually resolves to several edge addresses, and distinct
    /// edges often mean distinct token buckets — so spreading lanes across them
    /// can lift the per-IP ceiling that would otherwise cap the whole download.
    /// Addresses are reused cyclically when there are fewer of them than lanes,
    /// and ones known not to answer are left out while there are others.
    pub async fn pinned_to_edges(
        config: &HttpConfig,
        host: &str,
        port: u16,
        count: u16,
    ) -> Result<Self, ClientError> {
        let found = match &config.addresses {
            Some(known) => known.to_vec(),
            None => resolve_all(host, port).await?,
        };
        let mut addresses = edges::best_first(found);
        // From an IPv4 address there is no way to an IPv6 one.
        if let Some(from) = config.from {
            addresses.retain(|address| address.is_ipv4() == from.is_ipv4());
            if addresses.is_empty() {
                return Err(ClientError::NoAddresses { host: host.to_owned() });
            }
        }
        let working = addresses.iter().filter(|a| !edges::was_unreachable(a.ip())).count();
        if working > 0 {
            addresses.truncate(working);
        }
        Self::build(config, count, Some(Edges { host: host.to_owned(), addresses }))
    }

    fn build(config: &HttpConfig, count: u16, edges: Option<Edges>) -> Result<Self, ClientError> {
        let mut pool =
            Self { lanes: Vec::new(), cursor: AtomicUsize::new(0), config: config.clone(), edges };
        for index in 0..count.max(1) {
            let address = pool
                .edges
                .as_ref()
                .map(|edges| edges.addresses[index as usize % edges.addresses.len()]);
            let lane = pool.lane(LaneId(index), address)?;
            pool.lanes.push(lane);
        }
        Ok(pool)
    }

    fn lane(&self, id: LaneId, address: Option<SocketAddr>) -> Result<Lane, ClientError> {
        let reach = Reach::default();
        let mut builder = base_builder(&self.config, Role::Segment)?.connector_layer(reach.clone());
        if let (Some(edges), Some(address)) = (&self.edges, address) {
            builder = builder.resolve(&edges.host, address);
        }
        let client = builder.build().map_err(ClientError::Build)?;
        Ok(Lane { id, client, pinned: address.map(|address| address.ip()), reach })
    }

    /// Moves lanes whose address does not answer to one that does.
    ///
    /// `alone` is how long to wait when no lane has got through yet and there
    /// is nothing to compare with. Returns the lanes moved; what was asked of
    /// them is still waiting on the old connection.
    pub fn move_off_dead_edges(&mut self, alone: Duration) -> Vec<LaneId> {
        let Some(edges) = self.edges.as_ref().filter(|edges| edges.addresses.len() > 1) else {
            return Vec::new();
        };
        let quickest = self.lanes.iter().filter_map(|lane| lane.reach.took()).min();
        let patience = quickest.map_or(alone, |took| {
            (took * SLOWEST_TO_CONNECT).clamp(SOONEST_TO_GIVE_UP, took + LONGEST_BEHIND)
        });

        let mut moved = Vec::new();
        for at in 0..self.lanes.len() {
            let Some(dead) = self.lanes[at].pinned else { continue };
            if !self.lanes[at].reach.is_getting_nowhere(patience) {
                continue;
            }
            // Not reached down this line says nothing of the others.
            if self.config.from.is_none() {
                edges::could_not_reach(dead);
            }
            // One a lane has got through to, and the least used of those. Or
            // the next on the list, when nobody has got through to anything.
            let used = |ip: IpAddr| self.lanes.iter().filter(|l| l.pinned == Some(ip)).count();
            let proven = |ip: IpAddr| {
                self.lanes.iter().any(|l| l.pinned == Some(ip) && l.reach.took().is_some())
            };
            let here = edges.addresses.iter().position(|a| a.ip() == dead).unwrap_or(0);
            let count = edges.addresses.len();
            let next = (1..count)
                .map(|step| edges.addresses[(here + step) % count])
                .filter(|address| address.ip() != dead)
                .min_by_key(|address| {
                    let ip = address.ip();
                    (!proven(ip), edges::was_unreachable(ip), used(ip))
                });
            let id = self.lanes[at].id;
            if let Some(next) = next
                && let Ok(lane) = self.lane(id, Some(next))
            {
                tracing::info!(%dead, instead = %next.ip(), "an address of this server does not answer");
                self.lanes[at] = lane;
                moved.push(id);
            }
        }
        moved
    }

    /// Gives a lane a new connection, and to somewhere else if it never had one
    /// that is known to have been made. Over HTTP/3 none is.
    ///
    /// Over HTTP/2 everything a lane does shares one, and a connection that has
    /// died without a word would be handed the next request as well.
    pub fn renew(&mut self, id: LaneId) {
        let Some(at) = self.lanes.iter().position(|lane| lane.id == id) else { return };
        let onwards = usize::from(self.lanes[at].reach.took().is_none());
        let address = self.edges.as_ref().map(|edges| {
            let here = edges.addresses.iter().position(|a| Some(a.ip()) == self.lanes[at].pinned);
            edges.addresses[(here.unwrap_or(0) + onwards) % edges.addresses.len()]
        });
        if let Ok(lane) = self.lane(id, address) {
            self.lanes[at] = lane;
        }
    }

    pub fn len(&self) -> usize {
        self.lanes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lanes.is_empty()
    }

    pub fn lanes(&self) -> &[Lane] {
        &self.lanes
    }

    pub fn get(&self, id: LaneId) -> Option<&Lane> {
        self.lanes.iter().find(|lane| lane.id == id)
    }

    /// The next lane, round-robin, so load spreads evenly across flows.
    pub fn next_lane(&self) -> &Lane {
        let index = self.cursor.fetch_add(1, Ordering::Relaxed) % self.lanes.len();
        &self.lanes[index]
    }

    /// The next lane that is not to be avoided, or simply the next if all are.
    pub fn next_lane_but(&self, avoid: impl Fn(LaneId) -> bool) -> &Lane {
        let first = self.next_lane();
        let at = self.lanes.iter().position(|lane| lane.id == first.id).unwrap_or(0);
        (0..self.lanes.len())
            .map(|step| &self.lanes[(at + step) % self.lanes.len()])
            .find(|lane| !avoid(lane.id))
            .unwrap_or(first)
    }

    /// How many distinct edge addresses the lanes cover.
    pub fn distinct_edges(&self) -> usize {
        let mut seen: Vec<IpAddr> = self.lanes.iter().filter_map(Lane::pinned_ip).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }
}

/// Resolves a host to every address it offers.
pub async fn resolve_all(host: &str, port: u16) -> Result<Vec<SocketAddr>, ClientError> {
    let target = format!("{host}:{port}");
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host(&target)
        .await
        .map_err(|source| ClientError::Resolve { host: host.to_owned(), port, source })?
        .collect();
    if addresses.is_empty() {
        return Err(ClientError::NoAddresses { host: host.to_owned() });
    }
    Ok(addresses)
}

/// Suggested lane count and streams per lane for a target connection count.
///
/// Against an h2 origin, `1 x 16` gives one congestion window and `16 x 1`
/// throws away multiplexing's cheap cancellation. A middle shape — a few lanes
/// with several streams each — gets independent congestion control where it
/// matters and cheap stream cancellation where stealing needs it.
pub fn lane_topology(target_connections: u32) -> (u16, usize) {
    let target = target_connections.max(1);
    let lanes = match target {
        1..=2 => 1,
        3..=6 => 2,
        7..=12 => 3,
        _ => 4,
    };
    let streams = (target as usize).div_ceil(lanes as usize).max(1);
    (lanes, streams)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_h2_windows_are_raised_well_above_hypers_default() {
        // The whole point: hyper's 64 KiB default caps one stream near 3 MB/s
        // at a 20 ms RTT. These must be orders of magnitude larger.
        let config = HttpConfig::default();
        assert!(
            config.h2_stream_window >= 1 << 20,
            "stream window {} is too small to saturate a fast link",
            config.h2_stream_window
        );
        assert!(config.h2_connection_window >= config.h2_stream_window);

        // Sanity-check the arithmetic the default is chosen from: window
        // divided by RTT is the ceiling for one stream.
        let rtt_secs = 0.020;
        let ceiling_bytes_per_sec = f64::from(config.h2_stream_window) / rtt_secs;
        assert!(
            ceiling_bytes_per_sec > 125.0e6,
            "a single stream would cap at {:.0} B/s, below a gigabit",
            ceiling_bytes_per_sec
        );
        // And the 64 KiB default really is as bad as claimed.
        let default_ceiling = 65536.0 / rtt_secs;
        assert!(default_ceiling < 4.0e6, "sanity: hyper's default should be ~3 MB/s");
    }

    #[test]
    fn adaptive_window_sizing_stays_on_by_default() {
        // Load-bearing, and measured. Against a real h2 origin at ~170 ms RTT,
        // one connection:
        //
        //     64 KiB window, adaptive ON  -> 0.75 MB/s
        //     64 KiB window, adaptive OFF -> 0.16 MB/s   (4x slower)
        //     8 MiB  window, adaptive OFF -> 0.64 MB/s
        //
        // So the 64 KiB default genuinely does cripple a stream when it binds,
        // and either adaptive sizing or a large initial window prevents it.
        // Adaptive is the robust one, because it tracks the real
        // bandwidth-delay product instead of guessing a constant.
        let config = HttpConfig::default();
        assert!(config.h2_adaptive_window, "turning this off costs about 4x on a long path");
        assert!(config.h2_stream_window >= 1 << 20, "the belt to adaptive's braces");
    }

    #[test]
    fn clients_build_with_the_tuned_settings() {
        let config = HttpConfig::default();
        redirect_resolver(&config).expect("resolver client should build");
        LanePool::new(&config, 4).expect("lane pool should build");
    }

    #[test]
    fn a_lane_pool_hands_out_lanes_round_robin() {
        let pool = LanePool::new(&HttpConfig::default(), 3).unwrap();
        assert_eq!(pool.len(), 3);
        let first: Vec<LaneId> = (0..6).map(|_| pool.next_lane().id).collect();
        assert_eq!(
            first,
            vec![LaneId(0), LaneId(1), LaneId(2), LaneId(0), LaneId(1), LaneId(2)],
            "load must spread evenly across flows"
        );
    }

    #[test]
    fn lane_counts_are_always_at_least_one() {
        let pool = LanePool::new(&HttpConfig::default(), 0).unwrap();
        assert_eq!(pool.len(), 1, "zero lanes would mean no connections at all");
    }

    #[test]
    fn the_topology_avoids_both_degenerate_shapes() {
        // 1 x N is one congestion window; N x 1 throws away cheap cancellation.
        for target in [4u32, 8, 16, 32] {
            let (lanes, streams) = lane_topology(target);
            assert!(lanes >= 2, "{target} connections should use several lanes, got {lanes}");
            assert!(streams >= 2, "{target} connections should multiplex, got {streams}");
            assert!(
                u32::from(lanes) * streams as u32 >= target,
                "{lanes}x{streams} cannot reach {target} connections"
            );
        }
        // A single connection needs no fan-out at all.
        assert_eq!(lane_topology(1), (1, 1));
    }

    #[tokio::test]
    async fn localhost_resolves_and_pins_lanes() {
        let addresses = resolve_all("localhost", 80).await.expect("localhost should resolve");
        assert!(!addresses.is_empty());

        let pool = LanePool::pinned_to_edges(&HttpConfig::default(), "localhost", 80, 4)
            .await
            .expect("pinned pool should build");
        assert_eq!(pool.len(), 4);
        assert!(
            pool.lanes().iter().all(|lane| lane.pinned_ip().is_some()),
            "every lane should be pinned to an address"
        );
        // Distinct edges are capped by what DNS actually offered.
        assert!(pool.distinct_edges() <= addresses.len().min(4));
        assert!(pool.distinct_edges() >= 1);
    }

    #[tokio::test]
    async fn an_unresolvable_host_is_reported_not_panicked() {
        let error = resolve_all("this-host-does-not-exist.invalid", 443).await.unwrap_err();
        assert!(
            matches!(error, ClientError::Resolve { .. } | ClientError::NoAddresses { .. }),
            "got {error}"
        );
    }
}
