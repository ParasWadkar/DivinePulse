//! The wire protocol between the engine and its clients.
//!
//! Three things speak this: the CLI, the Tauri app, and the browser's native
//! messaging host. The host is the one that matters for security, because
//! everything it forwards originated in a web page.
//!
//! # Untrusted by construction
//!
//! A download request names a *file*, never a *directory*. The engine decides
//! where downloads go, from its own configuration; the request may only
//! suggest a leaf name, and even that is sanitised. This is deliberate: if the
//! protocol carried a destination path, then a compromised or malicious page
//! that reached the extension could write anywhere the user can — and
//! "validate the path carefully" is a weaker guarantee than "there is no path
//! to validate".
//!
//! # Framing
//!
//! Length-prefixed JSON: a little-endian `u32` byte count, then that many
//! bytes of UTF-8 JSON. The same framing Chrome uses for native messaging, so
//! the host can shuttle between the two without reframing.

use serde::{Deserialize, Serialize};

/// Refuse anything larger than this before allocating for it, so a bad length
/// prefix cannot be turned into a memory exhaustion.
pub const MAX_FRAME_BYTES: u32 = 1 << 20;

/// Chrome's own cap on a message from an extension.
pub const MAX_NATIVE_MESSAGE_BYTES: u32 = 64 << 20;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed message: {0}")]
    Malformed(#[from] serde_json::Error),
    #[error("frame of {size} bytes exceeds the {limit} byte limit")]
    FrameTooLarge { size: u32, limit: u32 },
    #[error("connection closed before a complete frame arrived")]
    Truncated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct JobId(pub u64);

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "job{}", self.0)
    }
}

/// What a client asks a download to be.
///
/// Note the absence of any destination directory: see the module docs.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct DownloadRequest {
    pub url: String,
    /// Other addresses serving the same file, fetched from at the same time.
    ///
    /// Each is checked against the first before it is allowed to contribute
    /// a byte, and one that disagrees is dropped rather than failing the
    /// download. Only the app and the command line ever set these: a browser
    /// extension has no way to know that two addresses are one file, and a
    /// page that could claim it could aim half a download anywhere it liked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// A *suggested* leaf name. Sanitised by the engine, and overridden by the
    /// user's own rules; never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referrer: Option<String>,
    /// Forwarded from the browser so a cookie-gated download works. Treated as
    /// a secret: never logged, never echoed back in a status response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookies: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// A name and password for this one download.
    ///
    /// Set only by the app, from the add dialog, for the ordinary case of a
    /// link behind a login somebody has not saved. It takes precedence over
    /// anything in the Windows credential store for the same site, because
    /// typing a password here is a clearer instruction than having saved one
    /// some time ago.
    ///
    /// A browser extension never sets these: a page that could name a
    /// username and password could aim this app's credential handling at a
    /// server of its choosing and watch what it sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Treated exactly as `cookies` is: a secret. Never logged, never echoed
    /// back in a status response, and never written to the history row --
    /// which stores only whether a download needed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// What the browser believed the size to be, used only to decide whether
    /// the download is worth taking over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_hint: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// The named queue this download joins, if any.
    ///
    /// Set only by the app. A browser extension has no business naming one:
    /// the ids are opaque row numbers it could only guess at, and a page that
    /// could pick a queue could park a download in a switched-off one so that
    /// it never ran and nobody noticed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<i64>,
    /// Another copy is wanted, whatever is here already.
    ///
    /// Set only by the app, where somebody has just said so. Without it a
    /// file this machine already has waits to be asked for a second time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
    /// The browser is fetching this already, and will go on if it is refused.
    ///
    /// So it can be asked for first and then answered: an address is not all
    /// there is to a request, and what a form was sent for is something else
    /// when the address alone is asked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offered: bool,
}

/// Written out rather than derived, so the secrets stay secret.
///
/// The cookies have always been documented as never logged, and a derived
/// `Debug` quietly disagreed: one `tracing` line carrying a request would
/// have put a session cookie in a log file. Adding a password to the same
/// struct made the gap worth closing rather than noting. Both say whether
/// they are set, because that is the part worth debugging, and neither says
/// what they are.
impl std::fmt::Debug for DownloadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn held(value: &Option<String>) -> &'static str {
            if value.is_some() { "<set>" } else { "<unset>" }
        }
        f.debug_struct("DownloadRequest")
            .field("url", &self.url)
            .field("mirrors", &self.mirrors)
            .field("filename", &self.filename)
            .field("referrer", &self.referrer)
            .field("cookies", &held(&self.cookies))
            .field("user_agent", &self.user_agent)
            .field("username", &held(&self.username))
            .field("password", &held(&self.password))
            .field("size_hint", &self.size_hint)
            .field("mime", &self.mime)
            .field("queue", &self.queue)
            .finish()
    }
}

/// Most addresses one download may be told to fetch from at once.
pub const MAX_MIRRORS: usize = 8;

/// One named queue, as the window sees it.
///
/// Carries the live counts the store cannot know: the store can see what its
/// rows say, but which downloads are actually in flight is the engine's own
/// knowledge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueView {
    pub id: i64,
    pub name: String,
    pub max_concurrent: u32,
    pub enabled: bool,
    /// Downloads of this queue that hold a slot right now.
    pub running: u32,
    /// Downloads of this queue waiting for one.
    pub waiting: u32,
    /// Bytes per second shared by everything it runs; zero means no limit.
    #[serde(default)]
    pub speed_limit: u64,
}

impl DownloadRequest {
    /// Rejects anything the engine should not act on.
    ///
    /// Only `http` and `https` are accepted. `file:` would turn the extension
    /// into a local file reader, and `data:`/`blob:` carry their payload in
    /// the URL itself, which has no business going through a download engine.
    /// Checks a request from a browser extension.
    ///
    /// The strict form: http and https only. A page cannot be allowed to
    /// hand over an `ftp://` address — it would carry credentials in the
    /// URL, and it would let a web page reach file servers inside a network
    /// the browser itself could not reach.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with(false)
    }

    /// Checks a request, optionally allowing file-transfer protocols.
    ///
    /// `file_transfer` is true only for the application and the command
    /// line, where the address came from the person using them.
    pub fn validate_with(&self, file_transfer: bool) -> Result<(), String> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err("empty url".into());
        }
        if url.len() > 8192 {
            return Err("url is implausibly long".into());
        }
        let lower = url.to_ascii_lowercase();
        let web = lower.starts_with("http://") || lower.starts_with("https://");
        // A magnet link is how anyone starts a torrent, including by clicking
        // one on a page, so this is not gated the way `ftp` is: it names a
        // swarm by hash, carries no credentials, and reaches nothing a
        // browser could not reach for itself.
        let magnet = lower.starts_with("magnet:");
        // A path to a `.torrent` on this machine, which only the app and the
        // command line may name. A page that could hand one over would have
        // this process open an arbitrary local file of its choosing.
        let torrent_file = file_transfer && is_local_torrent_path(url);
        let transfer = file_transfer
            && (lower.starts_with("ftp://")
                || lower.starts_with("ftps://")
                || lower.starts_with("sftp://"));
        if !(web || magnet || torrent_file || transfer) {
            return Err(if file_transfer {
                "only http, https, magnet, ftp, ftps and sftp addresses, or a .torrent file, are accepted".into()
            } else {
                "only http, https and magnet addresses are accepted".to_owned()
            });
        }
        // Mirrors are http/https only, whatever `file_transfer` says. A
        // mirror contributes byte ranges over HTTP, so there is no sense in
        // which a magnet or an sftp address could be one, and accepting one
        // here would only produce a refusal later with further to fall.
        if !self.mirrors.is_empty() {
            // Capped because every mirror costs a probe and two sampled
            // windows before the first byte of the download is fetched, so
            // an unbounded list is an unbounded wait with nothing on screen.
            if self.mirrors.len() > MAX_MIRRORS {
                return Err(format!("at most {MAX_MIRRORS} mirrors"));
            }
            for mirror in &self.mirrors {
                let mirror = mirror.trim();
                if mirror.is_empty() || mirror.len() > 8192 {
                    return Err("a mirror address is empty or implausibly long".into());
                }
                let lower = mirror.to_ascii_lowercase();
                if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                    return Err("a mirror must be an http or https address".into());
                }
            }
        }

        if let Some(queue) = self.queue {
            // `file_transfer` is the app-or-browser distinction this function
            // already turns on twice above, used here for the third time
            // rather than taking a second flag that would always agree with
            // it. A browser naming a queue is refused rather than ignored:
            // ignoring it would let a page believe it had parked a download
            // somewhere it had not.
            if !file_transfer {
                return Err("a browser cannot choose a queue".into());
            }
            if queue <= 0 {
                return Err("that is not a queue".into());
            }
        }

        if self.username.is_some() || self.password.is_some() {
            // Refused rather than ignored, for the reason the queue above
            // is: a page that believed it had supplied a login would be
            // wrong about what this app was doing on its behalf. And a page
            // that could name one could point this app's credential
            // handling at a server of its choosing and watch what it sent.
            if !file_transfer {
                return Err("a browser cannot supply a username or password".into());
            }
            let long = |value: &Option<String>| value.as_ref().is_some_and(|it| it.len() > 256);
            if long(&self.username) || long(&self.password) {
                return Err("that username or password is implausibly long".into());
            }
        }

        if let Some(name) = &self.filename {
            if name.len() > 512 {
                return Err("filename is implausibly long".into());
            }
            // The engine sanitises too; rejecting here makes a hostile name
            // visible as an error rather than silently rewritten.
            if name.contains(['/', '\\', '\0']) {
                return Err("filename must be a leaf name, not a path".into());
            }
        }
        Ok(())
    }
}

/// Whether this is a path to a `.torrent` on this machine.
///
/// Checked as a path rather than by extension alone, because an extension
/// test on its own lets a scheme through: `file:///C:/x.torrent` and even
/// `javascript:x.torrent` end in `.torrent` and are emphatically not local
/// paths. So anything carrying a scheme is refused here and left to the
/// scheme checks, and a lone `X:` is read as a drive letter.
fn is_local_torrent_path(url: &str) -> bool {
    if url.contains("://") {
        return false;
    }
    // A scheme is a name followed by a colon. One letter before it is a
    // Windows drive, which is the one case that is a path and not a scheme.
    if let Some((head, _)) = url.split_once(':')
        && head.chars().count() != 1
    {
        return false;
    }
    std::path::Path::new(url)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("torrent"))
}

/// A browser extension the user has approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    /// Random per-installation id the extension generates once and keeps.
    pub client_id: String,
    /// Something the user will recognise, e.g. "Chrome on this PC".
    pub label: String,
    pub paired_at_unix: u64,
    /// Whether this browser may hand downloads over right now.
    ///
    /// Switching a browser off keeps its pairing, so switching it back on
    /// needs no new approval. That is the point of having it instead of
    /// revoking: revoking is a decision about trust, and "not today" is not
    /// that. Defaults to on so a pairing written before this existed keeps
    /// working.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// A pairing request waiting on the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairing {
    pub request_id: String,
    pub client_id: String,
    pub label: String,
    pub requested_at_unix: u64,
}

/// What to do once the queue drains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostActionSetting {
    #[default]
    Nothing,
    ExitApp,
    Sleep,
    Hibernate,
    Shutdown,
}

/// How good a video to fetch when a page is handed to yt-dlp.
///
/// A short list rather than a height in pixels. The sites this applies to
/// offer a handful of renditions, a free-text box invites `1079`, and the
/// window wants a dropdown either way. `Best` is the default and passes
/// nothing at all, so yt-dlp's own default choice stands rather than being
/// reimplemented here and left to drift.
///
/// What a cap means: a ceiling where the site offers something under it.
/// Where it does not -- a video published only at 1080p, with a 720p
/// ceiling -- the video is fetched anyway rather than refused. The
/// alternative is a download manager that declines to download a video
/// because it is too good, which nobody wants, and "worst available"
/// would answer a request for 720p with 144p.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoQuality {
    #[default]
    Best,
    UpTo1080,
    UpTo720,
    UpTo480,
    /// The audio only, in whatever container the site serves it in.
    ///
    /// Not a conversion to mp3: that needs ffmpeg and re-encodes what was
    /// already fine. This asks for the audio stream the site already has.
    AudioOnly,
    /// The sound as an MP3, for whatever plays nothing else. Needs ffmpeg.
    Mp3,
}

impl VideoQuality {
    /// The height ceiling, or `None` for no ceiling.
    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::UpTo1080 => Some(1080),
            Self::UpTo720 => Some(720),
            Self::UpTo480 => Some(480),
            Self::Best | Self::AudioOnly | Self::Mp3 => None,
        }
    }
}

/// Where the engine's own requests go on their way out.
///
/// Three choices rather than an optional address, because "no proxy" and
/// "whatever the machine is set up for" are genuinely different answers and
/// the second is what happens by default: the HTTP client reads `HTTP_PROXY`
/// and friends from the environment unless told not to. Without a `Direct`
/// to pick, a user on a machine with those set would have no way to ask for
/// a plain connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxySetting {
    /// Whatever the environment says.
    #[default]
    System,
    /// Straight out, whatever the environment says.
    Direct,
    /// Through [`Settings::proxy_address`].
    Manual,
    /// Whichever proxy a script decides, per address.
    ///
    /// The script's location is discovered the way the rest of the machine
    /// discovers it -- DHCP, then DNS -- which is what WPAD means. Nothing
    /// is read from [`Settings::proxy_address`].
    Auto,
    /// The same, with the script fetched from [`Settings::proxy_address`].
    ///
    /// Sharing that field rather than taking one of its own: it holds "the
    /// address this mode needs" in both cases, and a second field would be
    /// one more thing for `saveSettings` to drop.
    Pac,
}

/// Settings a client may read, and the desktop app may change.
///
/// `serde(default)` on the whole struct, so a field missing from the file is
/// filled from [`Settings::default`] rather than failing the parse. Without
/// it, every field added after a settings file was written made that file
/// unreadable — and the loader treats unreadable as "use the defaults", so
/// the user's own choices were silently thrown away on every start. That
/// included browser integration switching itself back on after being
/// turned off. Putting it on the struct rather than on each field means a
/// field added later cannot reintroduce the problem by being forgotten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Master switch for browser integration.
    ///
    /// Turning this off makes the engine refuse downloads handed over by the
    /// browser, so the browser keeps them itself. It is a convenience control,
    /// not a security boundary: the boundary is the pipe's DACL. Its value is
    /// that it can be flipped from the app, without hunting through browser
    /// settings, and it is enforced by the engine rather than only by the
    /// extension -- an extension-only switch would be cosmetic.
    pub browser_integration: bool,
    pub post_action: PostActionSetting,
    pub post_action_countdown_secs: u64,
    /// Downloads smaller than this are left to the browser.
    pub min_takeover_bytes: u64,
    /// Pick up interrupted downloads when the engine starts.
    ///
    /// The bytes and the resume journal outlive any crash, so this costs
    /// nothing but the decision to act on them. A download that needed
    /// browser cookies is left alone whatever this says: the cookies were
    /// never stored, so restarting it would only produce a refusal the user
    /// has no way to account for.
    pub resume_on_start: bool,
    /// Start DivinePulse when this user signs in.
    pub start_with_windows: bool,
    /// Fetch a new version of DivinePulse as soon as one is published.
    ///
    /// Fetching only. Putting it in place closes the app, so that is always
    /// asked for.
    pub auto_update: bool,
    /// Sort finished downloads into Video, Audio, Documents and so on.
    ///
    /// The folder names are a fixed list in the engine, never taken from a
    /// server or a URL, so they cannot be made to point outside the
    /// download folder.
    pub sort_into_folders: bool,
    /// Wake the machine when the schedule lets waiting downloads start.
    ///
    /// Only for a rule somebody wrote, with something waiting on it.
    pub wake_for_schedule: bool,
    /// A ceiling on the total download rate, in bytes per second; zero for
    /// none.
    ///
    /// Shared by every download rather than applied to each: a limit exists
    /// so that downloading does not take over the connection, and four
    /// downloads at a per-download 5 MB/s would be 20.
    pub speed_limit_bytes_per_sec: u64,
    /// The port torrents listen on for incoming peers. Zero for any free one.
    ///
    /// Until 0.4.0 this app opened no listening socket at all, which is a
    /// quieter failure than it sounds: a client that cannot be dialled can
    /// still download, by calling out to everybody else. But half of any
    /// swarm is behind the same problem, and two peers who can only dial out
    /// never meet. Worse, with nothing listening there is no port to
    /// advertise, so the DHT and local discovery announced none at all and
    /// trackers were handed a hard-coded 4240 that nothing was behind.
    ///
    /// A fixed number rather than a fresh one each start, because a port
    /// that moves cannot be forwarded by hand: a router rule names a port,
    /// and a rule that pointed at last week's port is worse than none.
    /// 51413 is what the rest of the world uses when it picks for you.
    pub torrent_port: u16,
    /// Whether to ask the router to forward that port (UPnP).
    ///
    /// The difference between a port being open on this machine and being
    /// reachable from the internet, which on a domestic connection is
    /// usually a NAT away. On, because the alternative is a setting that
    /// looks like it worked and did not.
    ///
    /// UPnP only. librqbit speaks no NAT-PMP or PCP, so a router that offers
    /// only those is a manual rule, which is the other reason the port above
    /// holds still.
    pub torrent_forward_port: bool,
    /// Whether a download is fetched over every line to the internet there is,
    /// a cable and Wi-Fi and a phone, and not only the one Windows prefers.
    ///
    /// Off unless asked for: the other one may be a phone that is paid for by
    /// the gigabyte.
    #[serde(default)]
    pub use_every_line: bool,
    /// Whether to accept and make uTP connections as well as TCP.
    ///
    /// uTP carries BitTorrent over UDP and yields to other traffic, so it is
    /// both more peers and a gentler neighbour on a shared line. A setting
    /// rather than a constant because librqbit's own default is TCP alone,
    /// with a note that it means to change that once its uTP is proven --
    /// so this is the one switch to reach for if torrents start misbehaving
    /// in a way nothing else explains.
    pub torrent_utp: bool,
    /// Extra trackers to announce every public torrent to.
    ///
    /// Empty, and opt-in, because it is a choice about who to tell what you
    /// are downloading rather than a tuning knob. A torrent that carries few
    /// trackers, or dead ones, finds far fewer peers than the swarm actually
    /// holds, and this is the usual remedy.
    ///
    /// Never applied to a private torrent: the torrent engine checks the
    /// private flag itself and leaves such a torrent's tracker list alone.
    /// That check is what makes this safe to offer -- without it, one
    /// setting could announce a private tracker's torrent to the world.
    pub torrent_trackers: Vec<String>,
    /// Whether a finished torrent keeps giving its bytes away.
    ///
    /// Off, and that is the considered answer rather than a cautious one.
    /// Seeding spends somebody's upload, and on a domestic connection
    /// spending the upload is what makes everything else feel slow. The
    /// engine's rule has always been not to do it unasked; this setting is
    /// the asking, so the rule stands either way.
    pub seed_after_download: bool,
    /// Stop seeding once this much has been given back, as a percentage of
    /// the torrent's size. Zero for no target.
    ///
    /// A percentage rather than a fraction because it crosses the wire and
    /// sits in a dropdown, and `150` survives both more honestly than
    /// `1.5` does.
    pub seed_ratio_percent: u32,
    /// Stop seeding after this long. Zero for no target.
    ///
    /// Beside the ratio rather than instead of it: on a torrent nobody
    /// else wants, a ratio target is never reached and only a clock ends
    /// it. Whichever comes first wins.
    pub seed_minutes: u64,
    /// A ceiling on what seeding hands out, in bytes per second; zero for
    /// none.
    ///
    /// Separate from the download limit on purpose. While a torrent is
    /// still downloading, limiting the upload throttles the download too --
    /// BitTorrent's choking is reciprocal -- so this applies only once
    /// there is nothing left to fetch.
    pub seed_upload_limit_bytes_per_sec: u64,
    /// How many downloads may run at once. The rest wait their turn.
    ///
    /// This is about the origin and the link, not the disk: every running
    /// download opens its own fan of connections, so ten at once is not ten
    /// times faster, it is the same bandwidth cut ten ways with ten times
    /// the chance of tripping a rate limit. The scheduler already decides
    /// how many *connections* a single download deserves; this decides how
    /// many downloads get to make that decision simultaneously.
    pub max_concurrent_downloads: u32,
    /// Where new downloads go; empty means the user's Downloads folder.
    ///
    /// Empty rather than a resolved path so the default keeps following the
    /// account: a settings file copied to another machine or profile should
    /// not carry a hardcoded `C:\Users\someone\Downloads` that does not
    /// exist there.
    ///
    /// Only the app and the CLI can set it -- the engine refuses settings
    /// changes from the browser side. That matters more here than for any
    /// other setting: a page that could choose the folder could choose the
    /// Startup folder.
    ///
    /// Applies to downloads started afterwards. One already queued or
    /// running keeps the folder it was given, because its part file and
    /// journal are already there and moving them mid-transfer would only
    /// lose them.
    pub download_dir: String,
    /// Browsers the user has removed from the list in the window.
    ///
    /// Only hidden from view: a hidden browser is still registered, still
    /// pairable, and listed again the moment it is restored. Stored by name
    /// rather than as a flag on each row because most of these browsers are
    /// not paired with anything, so there is no row of ours to hang it on.
    pub hidden_browsers: Vec<String>,
    /// How good a video to fetch when a page is handed to yt-dlp.
    ///
    /// Only the video path reads this. An ordinary download of a file that
    /// happens to be a video has one rendition -- the one at the address --
    /// and there is nothing for a quality preference to choose between.
    pub video_quality: VideoQuality,
    /// The language to fetch subtitles in as well, as `en` or `pt-BR`, or
    /// `all`; empty for none.
    #[serde(default)]
    pub video_subtitles: String,
    /// How much may be downloaded in [`Self::data_allowance_hours`], after
    /// which everything waits for the next such period; zero for no limit.
    #[serde(default)]
    pub data_allowance_bytes: u64,
    #[serde(default = "a_day")]
    pub data_allowance_hours: u32,
    /// Offer to download an address when one is copied.
    ///
    /// Off unless asked for. What somebody copies is their business, and a
    /// program that looks at all of it should have been told to.
    #[serde(default)]
    pub watch_clipboard: bool,
    pub proxy: ProxySetting,
    /// The proxy to use when [`Settings::proxy`] is `Manual`.
    ///
    /// A whole address rather than a host and a port, because the scheme is
    /// what picks between an HTTP proxy and a SOCKS one:
    /// `http://host:3128`, `socks5://host:1080`, or `socks5h://host:1080` to
    /// have the proxy resolve names too.
    ///
    /// Credentials are deliberately not accepted here. This string is kept
    /// in `settings.json` in the clear, and a proxy password belongs in
    /// Windows Credential Manager -- so an address carrying one is refused
    /// rather than quietly written to a file the user does not know is
    /// holding it. Authenticated proxies wait for that to be wired up.
    pub proxy_address: String,

    /// Whether a finished download is handed to Windows Defender.
    ///
    /// On by default: it is the scanner the machine already has, and the
    /// scan is the same one the right-click menu runs. Nothing is ever
    /// removed on a detection -- see `idm_engine::scan` -- so the worst
    /// this costs somebody who leaves it on is a few seconds per file.
    pub scan_downloads: bool,

    /// A program to run once each download has finished; empty for none.
    ///
    /// The full path to an `.exe`, and nothing else: see `idm_engine::hook`
    /// for why a `.bat` is refused and why there is no command line here.
    /// Vetted when it is set, and again before every run, because the
    /// download folder it must not live in can change afterwards.
    pub hook_program: String,
    /// The arguments the hook is given, one per element.
    ///
    /// A list rather than a command line, because a list is the thing
    /// `CreateProcess` actually takes and a command line would have to be
    /// parsed back into one by something — which is where a file name the
    /// server chose turns into a command. `{path}`, `{name}` and `{folder}`
    /// are substituted.
    pub hook_arguments: Vec<String>,

    /// Whether a finished `.zip` is unpacked into a folder beside it.
    ///
    /// Off by default, unlike the virus check. Scanning looks at a file;
    /// this one writes files the person did not ask for, into a folder they
    /// did not name, and doing that unasked is the kind of helpfulness that
    /// fills a Downloads folder with surprises. The archive is never
    /// deleted either way.
    pub extract_zips: bool,

    /// Whether the small web interface listens on the network.
    ///
    /// Off by default, and the only setting here that opens a port. See
    /// `idm_engine::web` for what it will and will not do.
    pub web_interface: bool,
    /// The port it listens on; zero means the default.
    pub web_port: u16,

    /// Whether the aria2-compatible JSON-RPC endpoint listens.
    ///
    /// Off by default, like the web interface, and a separate switch
    /// because the two are not the same risk. The web interface cannot add
    /// a download; this one exists to. It binds loopback only -- see
    /// `idm_engine::rpc` -- so switching it on exposes nothing to the
    /// network on its own.
    pub rpc_interface: bool,
    /// The port it listens on; zero means the default.
    pub rpc_port: u16,
}

/// The port the web interface listens on when nothing else is chosen.
///
/// High, and not one anything well known uses, so switching the interface
/// on does not collide with a web server or a media box already running.
pub const DEFAULT_WEB_PORT: u16 = 8077;

/// The port the RPC endpoint listens on when nothing else is chosen.
///
/// aria2's own default, because the whole point is that a client which has
/// never been configured finds it.
pub const DEFAULT_RPC_PORT: u16 = 6800;

impl Settings {
    /// The web interface's port, with zero read as "whatever the default
    /// is" so a settings file written before the field existed, or by
    /// somebody clearing the box, still names a real port.
    pub fn web_port_or_default(&self) -> u16 {
        if self.web_port == 0 { DEFAULT_WEB_PORT } else { self.web_port }
    }

    /// The RPC endpoint's port, with zero read the same way.
    pub fn rpc_port_or_default(&self) -> u16 {
        if self.rpc_port == 0 { DEFAULT_RPC_PORT } else { self.rpc_port }
    }
}

fn a_day() -> u32 {
    24
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            browser_integration: true,
            // Never shut a machine down unless asked.
            post_action: PostActionSetting::Nothing,
            post_action_countdown_secs: 60,
            min_takeover_bytes: 2 << 20,
            // A download manager that forgets what it was doing when the
            // machine rebooted is the thing people complain about, and the
            // machinery to avoid it is already paid for.
            resume_on_start: true,
            // Never without being asked: adding yourself to someone's
            // startup is theirs to decide.
            start_with_windows: false,
            // On, because a fix nobody has is not a fix, and a dozen megabytes
            // every few weeks is nothing to a download manager.
            auto_update: true,
            // Enough that a handful of files from a browser all start, few
            // enough that dropping a hundred-link batch in does not open a
            // hundred fans of connections at once.
            max_concurrent_downloads: 4,
            // On, as the download managers people are used to do it.
            // A file whose type is not recognised stays where it would have
            // gone anyway, so nothing goes missing because of this.
            sort_into_folders: true,
            // On, because the rule that holds downloads back until three in
            // the morning was written for a machine nobody is sitting at.
            wake_for_schedule: true,
            speed_limit_bytes_per_sec: 0,
            // The number every other client reaches for when nobody has
            // chosen. A well-known port is no worse for privacy than a
            // random one -- what identifies a torrent client to anyone
            // watching is the protocol, not the port -- and it is the one
            // somebody looking up how to forward a port will be told.
            torrent_port: 51413,
            torrent_forward_port: true,
            use_every_line: false,
            torrent_utp: true,
            torrent_trackers: Vec::new(),
            // Not unasked. See the field.
            seed_after_download: false,
            // A fair share back, which is what most private trackers ask
            // for and a reasonable thing to give a public one.
            seed_ratio_percent: 100,
            seed_minutes: 0,
            seed_upload_limit_bytes_per_sec: 0,
            download_dir: String::new(),
            hidden_browsers: Vec::new(),
            // Not Direct: honouring the machine's own proxy configuration is
            // what every other program on it does, and a download manager
            // that quietly ignored it would look broken on exactly the
            // networks where a proxy is mandatory.
            // The best the site has, which is what somebody who has not
            // thought about it wants. A ceiling is a deliberate trade of
            // quality for bytes and nobody should get it by accident.
            video_quality: VideoQuality::Best,
            video_subtitles: String::new(),
            data_allowance_bytes: 0,
            data_allowance_hours: 24,
            watch_clipboard: false,
            proxy: ProxySetting::System,
            proxy_address: String::new(),
            scan_downloads: true,
            // Nothing runs anything until somebody says what.
            hook_program: String::new(),
            hook_arguments: Vec::new(),
            // Writing files nobody asked for is opt-in. See the field.
            extract_zips: false,
            // Nothing listens on the network unless somebody says so.
            web_interface: false,
            web_port: DEFAULT_WEB_PORT,
            rpc_interface: false,
            rpc_port: DEFAULT_RPC_PORT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    /// First message on every connection. The token proves the client could
    /// read a file only this user can read.
    ///
    /// `client_id` is a stable per-installation identifier used for pairing.
    /// It is not a credential: it says *which* extension is asking, so the
    /// user can approve or revoke it. The engine never treats it as proof of
    /// anything by itself.
    Hello {
        token: String,
        client: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
    },
    Enqueue(DownloadRequest),
    /// All jobs, or one.
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<JobId>,
    },
    Cancel {
        id: JobId,
    },
    /// Takes a failed download off the list, keeping what it has.
    ///
    /// Not a kind of [`Request::Cancel`], which deletes the partial file and
    /// records a decision to stop. This says only that the failure has been
    /// read; History keeps it, and it can still be started again.
    Dismiss {
        id: JobId,
    },
    /// Starts a paused or interrupted download again.
    Resume {
        id: JobId,
    },
    /// Starts a failed download again from its History row, after the
    /// engine itself no longer remembers it.
    ///
    /// `Resume` only ever finds a job in `Failed` while the process that
    /// failed it is still running: nothing failed survives a restart into
    /// the in-memory job list, because only unfinished jobs are restored.
    /// The bytes and journal on disk outlive that restart just as well as a
    /// paused download's do, so History needs its own way back to them,
    /// keyed by the store row rather than a session-local job id.
    ResumeFromHistory {
        row_id: i64,
        /// A replacement address, for a download whose link expired.
        ///
        /// Here rather than in [`Request::RefreshUrl`] because that one needs
        /// a live job to change, and a download that failed is not live: the
        /// registry drops it, and after a restart it was never in the
        /// registry at all. The bytes and the journal are still on disk
        /// either way, so reviving the row and reviving it at a new address
        /// are the same operation with one field different.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Stops a running download, keeping its bytes so it can go on later.
    Pause {
        id: JobId,
    },
    /// Holds everything that is under way or waiting its turn.
    ///
    /// Not the same as a [`Request::Pause`] for each. Every one of those
    /// opens a slot, and the next download in line would start in it, only to
    /// be stopped in its turn.
    PauseAll,
    /// Starts everything that is paused, in the order it stands in.
    ///
    /// Not what has failed: that stopped for a reason, and has a button of
    /// its own beside the reason.
    ResumeAll,
    /// As [`Request::PauseAll`], for the ones somebody picked out of the list.
    PauseThese {
        ids: Vec<JobId>,
    },
    /// Starts the ones somebody picked out, in the order they stand in.
    ///
    /// What has failed as well as what is paused: it was picked by hand.
    ResumeThese {
        ids: Vec<JobId>,
    },
    /// Calls a download something else, whether or not it is under way.
    ///
    /// A new name with no extension keeps the one it had.
    Rename {
        id: JobId,
        filename: String,
    },
    /// Points an existing download at a new address, keeping what it has.
    ///
    /// For a link that has expired, which is the commonest reason a resume
    /// cannot proceed: the bytes on disk are still good, only the way back
    /// to the rest of them has gone stale.
    RefreshUrl {
        id: JobId,
        url: String,
        /// Fresh headers to go with the fresh address.
        ///
        /// A signed link and the cookie that authorises it usually expire
        /// together, so replacing only the address gets the same refusal a
        /// moment later -- the download keeps the headers it was created
        /// with, and those are exactly the stale ones. Separate from the
        /// address because they are not always both stale: a link that
        /// simply timed out needs no new cookie.
        ///
        /// `None` leaves what the download already had, which is what a
        /// caller that only pasted an address means. Defaulted so a client
        /// built before these existed still sends a message that parses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        referrer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cookies: Option<String>,
    },
    /// Asks the user to approve this client. Never self-approving: the reply
    /// is only ever "pending" until a human says otherwise in the app.
    RequestPairing {
        label: String,
        /// Somebody pressed a button to ask, rather than the extension saying
        /// hello as it does each time it wakes. A browser that was turned
        /// down can only ask again this way.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        by_hand: bool,
    },
    /// How things stand with this client. Asks nothing of anybody, which is
    /// what sets it apart from [`Request::RequestPairing`].
    PairingState,
    /// Listing, approving, denying and revoking are all refused for browser
    /// clients, so a browser can neither pair itself nor see what else is
    /// paired.
    ListPairings,
    ApprovePairing {
        request_id: String,
    },
    DenyPairing {
        request_id: String,
    },
    RevokePairing {
        client_id: String,
    },
    /// Switches a paired browser on or off without unpairing it.
    ///
    /// Refused for browser clients, like every other change to who may do
    /// what: an extension that could switch itself back on would make the
    /// switch decoration.
    SetBrowserEnabled {
        client_id: String,
        enabled: bool,
    },
    GetSettings,
    SetSettings(Settings),
    /// The named queues, with what each is running right now.
    ///
    /// Queue management is refused for browser clients throughout, for the
    /// same reason pairing is: a queue decides what runs and when, and an
    /// extension that could switch one off could stop every download in it
    /// without anything in the window saying so.
    ListQueues,
    /// Creates a queue, or changes the concurrency of one with this name.
    SetQueue {
        name: String,
        max_concurrent: u32,
    },
    /// Switches a queue on or off. Off stops it starting anything more; it
    /// does not stop what is already running.
    EnableQueue {
        id: i64,
        enabled: bool,
    },
    /// Removes a queue. Its downloads are kept and become unqueued.
    RemoveQueue {
        id: i64,
    },
    /// Moves a download into a queue, or out of one with `None`.
    AssignQueue {
        id: JobId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue: Option<i64>,
    },
    /// Puts downloads in this order, first to start first.
    ///
    /// The whole order somebody is looking at rather than one move within
    /// it. A move would only make sense against the engine's own order, and
    /// the list being dragged may be sorted by name; sent whole, what was on
    /// screen is what results. It cannot race a download being added either:
    /// anything not named keeps its place after everything that is.
    ReorderJobs {
        order: Vec<JobId>,
    },
    /// Which files of a torrent to fetch, by their index in its file list.
    ///
    /// A torrent whose metadata names more than one real file stops and
    /// waits for this instead of guessing, so the first answer is what lets
    /// it start. Sent again while it runs, it changes the answer. Indices,
    /// not names: a torrent may hold two files of the same name in different
    /// folders, and padding keeps its number.
    ChooseTorrentFiles {
        id: JobId,
        files: Vec<usize>,
    },
    /// Caps one download's rate, in bytes per second; zero lifts the cap.
    ///
    /// Takes effect at once on a download already running, because the
    /// limiter it is given is the one the running task holds.
    SetJobLimit {
        id: JobId,
        bytes_per_sec: u64,
    },
    /// Caps everything one queue runs, in bytes per second; zero lifts it.
    ///
    /// Separate from `SetQueue`, which creates a queue or renames one by
    /// name: a limit is set on a queue that already exists, by id, and
    /// folding it into the upsert would make every caller that only wanted
    /// to change the concurrency state a limit as well.
    SetQueueLimit {
        id: i64,
        bytes_per_sec: u64,
    },
    /// Stops a finished torrent giving its bytes away.
    ///
    /// Separate from `Pause`, which refuses a job that has completed -- and
    /// a seeding torrent has completed, which is the whole point of the
    /// distinction. Seeding is work that outlives the download, so stopping
    /// it is its own decision rather than an odd corner of pausing.
    StopSeeding {
        id: JobId,
    },
    /// A torrent's files, peers and trackers.
    ///
    /// Asked for while somebody is looking rather than carried on every
    /// status: a torrent may hold thousands of files, and all of them have a
    /// figure that moves.
    TorrentDetails {
        id: JobId,
    },
    /// Fetches one file of a torrent from the front, so it can be opened
    /// before the rest arrives. `None` goes back to the torrent choosing its
    /// own order, which is the faster way to get all of it.
    FetchInOrder {
        id: JobId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<usize>,
    },
    /// Cancels an armed post-download action during its countdown.
    CancelPostAction,
    /// What the machine is about to do, if anything, and how long is left.
    ///
    /// Asked for on every tick rather than pushed on arming, because a
    /// countdown is only useful if the number in front of somebody keeps
    /// going down, and a window that opened mid-countdown has missed any
    /// event it was not there for.
    ArmedAction,
    /// Which port, if any, torrents are listening on, and whether anybody
    /// has been seen to reach it.
    ///
    /// Asked for rather than read off the setting, because the two can
    /// differ: a port something else already holds is swapped for a free
    /// one. Listening is not the same as being reachable, so the second half
    /// of the answer is kept apart from the first -- see `reached` in the
    /// reply.
    ///
    /// `None` also means the torrent engine has not started yet, which it
    /// does not until the first torrent. The two are told apart by the
    /// window from whether anything torrent-shaped is running.
    TorrentPort,
    /// How much of the data allowance is used, if there is one.
    DataAllowance,
    /// Looks at a playlist, a channel or a feed from now on, and downloads
    /// what is new.
    Follow {
        url: String,
        /// Only titles with all of these words, and none that have a minus
        /// before them. Nothing for all of them.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        words: String,
    },
    Unfollow {
        id: u64,
    },
    ListFollows,
    /// Looks at every followed list now.
    CheckFollows,
    /// Lists what is inside an archive without downloading it.
    ///
    /// Refused for browser clients. It is a fetch of this program's
    /// choosing to an address a page would be naming, which is the shape
    /// of a request somebody else's server should not be able to make
    /// this machine send.
    PeekArchive {
        url: String,
    },
    /// Collects the links on a page, without downloading any of them.
    ///
    /// Refused for browser clients, and more firmly than most: this makes
    /// the engine fetch pages of its own accord, one after another, at an
    /// address somebody else's page would be choosing. An extension that
    /// could ask for this could use this machine to read a site it cannot
    /// reach itself.
    GrabLinks {
        url: String,
        #[serde(default)]
        follow: GrabDepth,
    },
    /// Everything still to download, as a text list.
    ///
    /// Refused for browser clients: the list says what this person is
    /// fetching and from where, which is theirs and not a page's.
    ExportList,
    /// Reads a list of downloads and queues what is in it.
    ///
    /// Refused for browser clients, and this one hardly needs arguing: it
    /// turns a block of text into any number of downloads, so a page that
    /// could send one could queue a thousand.
    ///
    /// `name` is only used to tell `.ef2` from the text formats; nothing
    /// is read from disk here, because the file was opened by the app.
    ImportList {
        name: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue: Option<i64>,
    },
    /// The bandwidth schedule, and what it is doing now.
    ///
    /// Refused for browser clients along with the other two: a schedule
    /// decides what runs and when, exactly as a queue does, and an
    /// extension that could switch one off could stop every download
    /// without anything in the window saying so.
    ListBandwidthRules,
    /// Adds a rule, or replaces the one with this id.
    SetBandwidthRule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<i64>,
        days: u8,
        start_minute: u16,
        end_minute: u16,
        bytes_per_sec: u64,
        stop: bool,
    },
    RemoveBandwidthRule {
        id: i64,
    },
    /// Which sites and proxies have a password saved, never the passwords.
    ///
    /// Refused for browser clients, along with the other two: between them
    /// they say what this person has an account with and then change it.
    ListCredentials,
    /// Saves a password, replacing anything saved for the same thing.
    SetCredential {
        scope: CredentialScope,
        username: String,
        password: SecretString,
    },
    /// Forgets one. Forgetting what is not there succeeds.
    RemoveCredential {
        scope: CredentialScope,
    },
    /// The external programs the app can run, and whether each is here.
    ///
    /// Refused for browser clients along with `FetchSidecar`: between them
    /// they say what this machine has installed and then install more, and
    /// a web page gets to ask for neither.
    ListSidecars,
    /// Downloads one of them, checked against the pinned hash, and installs
    /// it.
    ///
    /// Never automatic, and the request carries no address: the name picks
    /// an entry out of a manifest compiled into the binary, so a client
    /// cannot choose what gets downloaded and run, only which of two known
    /// things to fetch.
    FetchSidecar {
        name: String,
    },
    Ping,
}

impl Request {
    /// What only the person at this machine may ask for, and the words for
    /// refusing it.
    ///
    /// `None` means any client may send it; `Some(what)` completes the
    /// sentence "the web interface cannot *what*".
    ///
    /// # Why this is one exhaustive match
    ///
    /// It used to be a check inside each handler, which meant authority was
    /// decided by whoever remembered to thread the client through -- and
    /// three handlers did not take one at all, so `RefreshUrl` and
    /// `ResumeFromHistory` would accept a *replacement address* from a
    /// browser page or from the network, pointing a download the user had
    /// approved at somebody else's bytes. The hole was not a missing check
    /// so much as a shape in which a missing check is invisible.
    ///
    /// Written out variant by variant with no `_` arm, so a request added
    /// later does not compile until somebody has decided which side of this
    /// it is on.
    pub fn local_only(&self) -> Option<&'static str> {
        match self {
            // The browser integration's whole job, and the pairing that
            // earns it. Nothing here reaches past one download.
            Request::Hello { .. } | Request::Ping | Request::Enqueue(_) => None,
            Request::RequestPairing { .. } | Request::PairingState => None,

            // What the web interface may do: look at what is downloading,
            // and stop or start it. None of these names an address, so none
            // of them can change what a download fetches.
            Request::Status { .. }
            | Request::Pause { .. }
            | Request::Resume { .. }
            | Request::PauseAll
            | Request::ResumeAll
            | Request::PauseThese { .. }
            | Request::ResumeThese { .. }
            | Request::Cancel { .. } => None,

            // Both of these carry a replacement address for a download that
            // already exists. That is the dangerous shape: the file keeps
            // the name the user approved and the bytes come from somewhere
            // else.
            Request::Dismiss { .. } => Some("tidy the download list"),
            Request::Rename { .. } => Some("rename a download"),
            Request::RefreshUrl { .. } => Some("change where a download fetches from"),
            Request::ResumeFromHistory { .. } => Some("restart a download from History"),

            Request::ListPairings
            | Request::ApprovePairing { .. }
            | Request::DenyPairing { .. }
            | Request::RevokePairing { .. }
            | Request::SetBrowserEnabled { .. } => Some("manage pairings"),

            // Read as well as written. The settings hold the download
            // folder, the proxy address and the program a finished download
            // runs, and handing those out to a client that may not change
            // them is most of the way to changing them.
            Request::GetSettings | Request::SetSettings(_) => Some("see or change settings"),

            Request::ListQueues
            | Request::SetQueue { .. }
            | Request::EnableQueue { .. }
            | Request::RemoveQueue { .. }
            | Request::AssignQueue { .. }
            | Request::ReorderJobs { .. }
            // Which files are worth fetching is the same kind of decision
            // as how a queue is arranged -- it decides what the engine
            // spends a connection on -- and not one a paired browser gets
            // to reach for.
            | Request::ChooseTorrentFiles { .. }
            | Request::FetchInOrder { .. }
            // Read-only, and still not for a browser: it is a list of
            // strangers' addresses.
            | Request::TorrentDetails { .. }
            | Request::StopSeeding { .. }
            | Request::SetJobLimit { .. }
            | Request::SetQueueLimit { .. } => Some("manage queues"),

            Request::ListBandwidthRules
            | Request::SetBandwidthRule { .. }
            | Request::RemoveBandwidthRule { .. } => Some("change the download schedule"),

            Request::ListCredentials
            | Request::SetCredential { .. }
            | Request::RemoveCredential { .. } => Some("see or change saved passwords"),

            Request::ListSidecars | Request::FetchSidecar { .. } => Some("install programs"),

            // Each makes this process fetch an address somebody else chose.
            Request::PeekArchive { .. } => Some("ask what is inside an archive"),
            Request::GrabLinks { .. } => Some("ask for the links on a page"),

            Request::ExportList => Some("read the download list"),
            Request::ImportList { .. } => Some("import a list of downloads"),

            // Shutting the machine down is cancelled from the screen that
            // offered it.
            Request::CancelPostAction => Some("cancel what happens after downloads finish"),
            // Not a secret exactly, but it says this machine is about to be
            // unattended, which is not something to hand to the network.
            Request::ArmedAction => Some("ask what happens after downloads finish"),
            // Nothing secret, but it is a fact about this machine's
            // network rather than about a download, and the browser side
            // is given downloads only.
            Request::TorrentPort | Request::DataAllowance => Some("see or change settings"),
            // Following makes this machine fetch from then on, unattended.
            Request::ListFollows
            | Request::CheckFollows
            | Request::Follow { .. }
            | Request::Unfollow { .. } => Some("see or change which lists are followed"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    /// The connection went away and the engine is waiting to try again.
    ///
    /// Distinct from `Paused`, which the user chose, and from `Failed`,
    /// which is final. The bytes and the journal are intact and the engine
    /// will pick it up again by itself, so the window can say so instead of
    /// showing a failure the user is expected to act on.
    Reconnecting,
    Completed,
    Failed,
    /// Stopped because the user said so.
    ///
    /// Distinct from `Failed` because nothing went wrong, and the window
    /// should not offer to diagnose a decision. It was a `Failed` job whose
    /// error read "cancelled" until this existed, which meant every reader
    /// had to compare that word against a field the server also writes to.
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub id: JobId,
    pub url: String,
    pub filename: String,
    /// Where the file is, or is going -- so a client can reveal it once the
    /// job completes without a second round trip to ask.
    pub output_dir: String,
    pub state: JobState,
    pub downloaded: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    pub bytes_per_sec: f64,
    pub connections: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What *kind* of failure, as the stable dotted code.
    ///
    /// Beside `error` rather than instead of it, because the two answer
    /// different questions: `error` is the sentence shown to the person,
    /// and this is what the window matches on to decide which button to
    /// offer. Matching on the sentence would make the prose load-bearing,
    /// so rewording a message would silently remove a button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    /// Seconds until the next reconnection attempt, while `Reconnecting`.
    ///
    /// Shown so a wait looks like a wait rather than a stall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_in_secs: Option<u64>,
    /// Something the download decided quietly that the person should know.
    ///
    /// Not an error: the download is fine and is carrying on. This is for
    /// what was asked for and is not being used -- an extra address that
    /// turned out to serve different bytes, say. Dropping it is right;
    /// dropping it without a word leaves somebody who typed that address
    /// with no way to tell whether it did anything at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The queue holding this download, if any.
    ///
    /// Both the id and the name, because the window needs each: the id to
    /// show which entry of the queue picker is the current one, the name to
    /// put on the job without a second round trip to look it up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_name: Option<String>,
    /// A cap on this download alone, in bytes per second; zero for none.
    ///
    /// Sits inside the shared limit rather than beside it, so it can only
    /// ever slow this download further.
    #[serde(default)]
    pub speed_limit: u64,
    /// Its place in the order downloads are started in, lowest first.
    ///
    /// One order across every queue, though a queue only ever compares its
    /// own: that way the list on screen and the order things start in are
    /// the same list.
    #[serde(default)]
    pub position: i64,
    /// What a torrent is doing that an ordinary download never does.
    ///
    /// Absent for everything else, which is most things, hence the `Option`
    /// rather than a pile of zeroes on every HTTP download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentView>,
    /// This machine has the file, and nothing is fetched until somebody says
    /// they want it again.
    ///
    /// The job is `Paused` for as long as this is set. Resuming it is the
    /// answer yes, and dismissing it the answer no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already: Option<AlreadyHave>,
    /// Whether [`Request::Rename`] would be listened to.
    ///
    /// Said rather than left to be found out: a torrent's files are named by
    /// the torrent, a video's by what is putting it together, and a button
    /// that only ever refuses is worse than none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_rename: bool,
}

/// The copy of a file that was there before it was asked for again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlreadyHave {
    /// When it was downloaded, in milliseconds since 1970.
    pub when_ms: u64,
    pub path: String,
    /// Whether it is still where it was saved.
    pub there: bool,
    /// Whether this program fetched it, rather than finding it in the
    /// download folder.
    pub downloaded: bool,
}

/// A torrent's own side of a job: what it is giving away, and to whom.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TorrentView {
    /// Bytes handed to other peers over the life of this session.
    pub uploaded: u64,
    pub upload_bytes_per_sec: f64,
    /// Connected peers that already hold the whole torrent.
    pub seeders: u32,
    /// Connected peers still missing some of it.
    pub leechers: u32,
    /// Still giving bytes away after finishing.
    ///
    /// Not a [`JobState`]: the download is over and its outcome is
    /// `Completed` whatever happens next. Seeding is an activity after the
    /// outcome, not an outcome of its own, and making it a state would mean
    /// teaching every exhaustive match in the engine, the store and the
    /// aria2 facade a fifth word none of them has an honest use for.
    pub seeding: bool,
    /// Seconds until seeding stops on its own, when a time target is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_stops_in_secs: Option<u64>,
    /// Waiting to be told which files to fetch.
    pub choosing: bool,
    /// Seconds left to answer before the download gives up, while `choosing`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choose_within_secs: Option<u64>,
    /// Distinct peers heard of so far, connected or not.
    #[serde(default)]
    pub known: u32,
    /// Peers being dialled right now.
    #[serde(default)]
    pub connecting: u32,
    /// Seconds left by the torrent engine's own estimate, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_secs: Option<u64>,
    /// How many files it holds, padding aside. Zero until that is known.
    #[serde(default)]
    pub file_count: usize,
    /// Every file the torrent holds, once its metadata has arrived.
    ///
    /// Sent in a status only while `choosing`, when the window needs it to
    /// ask the question. The rest of the time it is behind
    /// [`Request::TorrentDetails`], so that a torrent of thousands of files
    /// is not repeated in full twice a second to nobody.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<TorrentFile>,
}

/// The parts of a torrent worth a pane of their own.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TorrentDetails {
    /// The folder `files` are relative to, once the torrent has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub files: Vec<TorrentFile>,
    /// Whether `files` carries progress. Not while the files on disk are
    /// being checked, when the honest figure is "unknown" and not zero.
    pub files_measured: bool,
    /// The file being fetched from the front, if one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_order: Option<usize>,
    pub peers: Vec<TorrentPeer>,
    /// Scheme, host and port. Never the path, which on a private tracker is
    /// the account's passkey.
    pub trackers: Vec<String>,
}

/// One peer a torrent is connected to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentPeer {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub fetched: u64,
    pub uploaded: u64,
    /// Whether it dialled this machine rather than being dialled.
    pub incoming: bool,
}

/// One file inside a torrent, as the window needs to list it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentFile {
    /// Its place in the torrent's own list, which is what `ChooseTorrentFiles`
    /// names it by.
    ///
    /// Carried rather than taken from the position in this list, because
    /// padding below keeps its number: a window that hid the padding and
    /// then counted would ask for different files than the ones it showed.
    pub index: usize,
    pub path: String,
    pub length: u64,
    /// Filler that lines real files up with piece boundaries. Not worth a row.
    pub padding: bool,
    /// Whether this file is being fetched.
    pub chosen: bool,
    /// Verified bytes of it on disk.
    #[serde(default)]
    pub downloaded: u64,
}

/// A post-download action counting down, as the window needs to show it.
///
/// Seconds rather than a deadline: the two ends of this do not share a
/// clock, and a window that worked out the remaining time from a timestamp
/// would disagree with the engine by however far the two had drifted --
/// visibly, on a number ticking down in front of somebody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedView {
    /// What will happen, in words fit to show: "shut down", "sleep".
    pub action: String,
    /// Whole seconds until it happens.
    pub seconds_left: u64,
}

/// A password on its way to the engine, which does not print itself.
///
/// Serialises as a plain string, because it has to cross the wire as one.
/// The whole of its job is `Debug`: `Request` derives `Debug`, and the day
/// somebody adds `tracing::debug!(?request)` to the dispatch loop -- which
/// is an obvious and reasonable thing to add -- is the day every password
/// typed into this app is written to a log. A field that cannot print
/// itself makes that impossible rather than merely discouraged.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The password itself, where it is about to be used.
    ///
    /// Named so that reading it is conspicuous in a diff.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

/// What a saved password is for.
///
/// Deliberately not a raw vault target. A client that could name the target
/// could name `Microsoft/OneDrive` just as easily, and then read, replace
/// or delete credentials this program has no business touching. The engine
/// derives the target from this, so the only reachable names are its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CredentialScope {
    /// A site that asks for a password, keyed by origin.
    Site { url: String },
    /// A proxy that asks for one, keyed by the address it was configured as.
    Proxy { address: String },
}

/// One saved password, without the password.
///
/// There is no field for it, so showing the user what is saved cannot put a
/// secret on the screen without this type changing shape first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CredentialView {
    pub scope: CredentialScope,
    pub username: String,
    /// How to say what this is for, in one line.
    pub label: String,
}

/// One file inside an archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntryView {
    /// The name exactly as the archive stores it.
    ///
    /// For showing, not for opening: it has not been sanitised, and
    /// anything that unpacks an archive applies its own rules about what a
    /// name may be.
    pub name: String,
    pub compressed: u64,
    pub uncompressed: u64,
    pub is_directory: bool,
}

/// How far a link grab goes.
///
/// Two values rather than a depth number. "Depth" is the one parameter
/// that turns collecting the links off a page into crawling a site, so
/// there is no number here for anybody to raise: the second value reads
/// the pages the first page links to, and stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrabDepth {
    /// Only the page that was named.
    #[default]
    ThisPage,
    /// That page, and the pages it links to.
    AndWhatItLinksTo,
}

/// One link found on a page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrabbedLinkView {
    pub url: String,
    /// The link's own text, for showing beside the address.
    pub text: String,
    /// The page it was found on, which matters once more than one was read.
    pub from: String,
    /// Which folder this would be sorted into, when that is known.
    ///
    /// The picker groups by it, so a page of fifty images and three
    /// archives can be narrowed to the three without reading addresses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// What to save it as, where that is known better than from the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One rule in the bandwidth schedule, as a client sees it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BandwidthRuleView {
    pub id: i64,
    /// Which days, as a bitmask with Monday in bit 0.
    pub days: u8,
    /// Minutes past midnight, inclusive.
    pub start_minute: u16,
    /// Minutes past midnight, exclusive; 1440 is midnight at the end.
    ///
    /// An end *before* a start is a window that runs past midnight, and
    /// the days are then the days it starts on.
    pub end_minute: u16,
    /// Bytes per second, where zero means no limit.
    pub bytes_per_sec: u64,
    /// When true nothing downloads for the length of the window.
    pub stop: bool,
}

/// How much may still be downloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowanceView {
    pub limit: u64,
    pub used: u64,
    /// Used up, and downloads are waiting.
    pub spent: bool,
    /// Minutes until a new period may begin, or `None` before anything has
    /// been downloaded in this one. Not seconds, or a window that is sent only
    /// what has changed would be sent this every second.
    pub renews_in: Option<u64>,
}

/// A playlist or channel that is looked at for new videos.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowView {
    pub id: u64,
    pub url: String,
    pub title: String,
    /// Seconds since it was last looked at, or `None` before the first time.
    pub looked: Option<u64>,
    /// Why the last look came to nothing.
    pub error: Option<String>,
    /// How many downloads it has started.
    pub started: u64,
    #[serde(default)]
    pub feed: bool,
    /// What a title needs to have for it to be downloaded.
    #[serde(default)]
    pub words: String,
}

/// What the schedule is doing right now.
///
/// Sent beside the rules so the window can say so without working it out
/// for itself -- which would mean a second implementation of the overlap
/// rules in JavaScript, free to disagree with the one that matters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleNow {
    /// Bytes per second in force, where zero means no limit.
    pub bytes_per_sec: u64,
    /// Whether downloads are being held back entirely.
    pub stopped: bool,
    /// Whether a rule is deciding this, rather than the ordinary setting.
    pub from_a_rule: bool,
    /// Minutes until this could change, when anything is scheduled at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes_in: Option<u16>,
    /// Whether Windows would let this machine be woken: plugged in, and on
    /// battery. Absent when it would not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_allowed: Option<(bool, bool)>,
}

/// One external program, and what the app knows about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarView {
    pub name: String,
    /// The version the app pins, which is what a fetch would install --
    /// not necessarily the version of a copy already on this machine.
    pub version: String,
    /// What it is needed for, in terms of what the user wanted.
    pub why: String,
    /// How large the download is, so the question can be asked with the
    /// answer to "how much will this cost me" already in it.
    pub bytes: u64,
    pub present: bool,
    /// Whether the copy this app fetched is from before the version it pins
    /// now. It will not be run until it is fetched again.
    #[serde(default)]
    pub outdated: bool,
    /// Where a present copy came from, or why an absent one is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Welcome {
        version: String,
    },
    Accepted {
        id: JobId,
    },
    /// The request was understood and declined, with a reason fit to show a
    /// user. Distinct from `Error`, which means the request was malformed.
    Rejected {
        reason: String,
    },
    Status {
        jobs: Vec<JobStatus>,
    },
    /// The answer to [`Request::ArmedAction`]; `None` when nothing is armed.
    Armed {
        armed: Option<ArmedView>,
    },
    /// The answer to [`Request::DataAllowance`]; `None` when none is set.
    DataAllowance {
        allowance: Option<AllowanceView>,
    },
    /// The answer to everything about followed lists.
    Follows {
        follows: Vec<FollowView>,
    },
    /// The answer to [`Request::TorrentPort`]; `None` when nothing is
    /// listening, which includes the engine not having started.
    TorrentPort {
        port: Option<u16>,
        /// A peer from outside this network has dialled in, which proves the
        /// port is reachable. `false` proves nothing either way.
        reached: bool,
    },
    /// The answer to [`Request::TorrentDetails`].
    TorrentDetails {
        details: TorrentDetails,
    },
    /// Recorded; a human must now approve it in the app.
    PairingPending {
        request_id: String,
    },
    PairingApproved,
    /// The answer to [`Request::PairingState`].
    PairingState {
        /// Whether a download from this browser would be looked at: neither
        /// the browser integration nor this browser is switched off.
        enabled: bool,
        paired: bool,
        /// Whether a person has been asked and has not answered.
        waiting: bool,
    },
    Pairings {
        paired: Vec<PairedClient>,
        pending: Vec<PendingPairing>,
    },
    Settings(Settings),
    Queues {
        queues: Vec<QueueView>,
    },
    Sidecars {
        tools: Vec<SidecarView>,
    },
    Credentials {
        entries: Vec<CredentialView>,
    },
    BandwidthRules {
        rules: Vec<BandwidthRuleView>,
        now: ScheduleNow,
    },
    /// A list of downloads, written out.
    Listed {
        text: String,
        /// How many downloads it describes.
        items: usize,
    },
    /// What came of reading a list in.
    Imported {
        /// How many were queued.
        added: usize,
        /// How many the list held that were not: a line that is not an
        /// address, an entry needing a form submission, one the engine
        /// refused. Shown rather than swallowed, because a list that
        /// imported half of itself silently is worse than one that says so.
        skipped: usize,
    },
    Grabbed {
        links: Vec<GrabbedLinkView>,
        /// How many pages were read to find them.
        pages: usize,
        /// Why it stopped short, when it did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// These are the videos of a list, each with its title for a name,
        /// and not the links on a page.
        #[serde(default)]
        videos: bool,
        /// What is in a feed: RSS or Atom.
        #[serde(default)]
        feed: bool,
    },
    Archive {
        entries: Vec<ArchiveEntryView>,
        /// True when the archive holds more than was listed.
        truncated: bool,
        /// What the entries add up to unpacked, as far as they were read.
        total_uncompressed: u64,
    },
    Pong,
    Error {
        message: String,
    },
}

/// Encodes a value as a length-prefixed JSON frame.
pub fn encode<T: Serialize>(value: &T, limit: u32) -> Result<Vec<u8>, ProtocolError> {
    let body = serde_json::to_vec(value)?;
    let size = u32::try_from(body.len())
        .map_err(|_| ProtocolError::FrameTooLarge { size: u32::MAX, limit })?;
    if size > limit {
        return Err(ProtocolError::FrameTooLarge { size, limit });
    }
    let mut framed = Vec::with_capacity(4 + body.len());
    framed.extend_from_slice(&size.to_le_bytes());
    framed.extend_from_slice(&body);
    Ok(framed)
}

/// Reads one length-prefixed JSON frame.
///
/// The length is checked against `limit` *before* allocating, so a hostile or
/// corrupt prefix cannot be turned into a huge allocation.
pub async fn read_frame<R, T>(reader: &mut R, limit: u32) -> Result<T, ProtocolError>
where
    R: tokio::io::AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    use tokio::io::AsyncReadExt;

    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(ProtocolError::Truncated);
        }
        Err(error) => return Err(error.into()),
    }

    let size = u32::from_le_bytes(header);
    if size > limit {
        return Err(ProtocolError::FrameTooLarge { size, limit });
    }
    let mut body = vec![0u8; size as usize];
    reader.read_exact(&mut body).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            ProtocolError::Truncated
        } else {
            error.into()
        }
    })?;
    Ok(serde_json::from_slice(&body)?)
}

/// Writes one length-prefixed JSON frame.
pub async fn write_frame<W, T>(writer: &mut W, value: &T, limit: u32) -> Result<(), ProtocolError>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    use tokio::io::AsyncWriteExt;
    let framed = encode(value, limit)?;
    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {

    /// The window's dropdown values are these exact strings.
    ///
    /// Not a tidiness test. The Schedule tab shipped broken because a
    /// field was `start_minute` on one side and `startMinute` on the
    /// other, and Save silently did nothing -- no error, no clue. A
    /// setting whose name the two halves disagree about fails the same
    /// quiet way, and `UpTo1080` is exactly the shape where nobody can
    /// tell `up_to1080` from `up_to_1080` by looking. These strings
    /// appear verbatim as option values in `index.html`.
    #[test]
    fn the_quality_names_are_what_the_window_sends() {
        for (quality, name) in [
            (VideoQuality::Best, "best"),
            (VideoQuality::UpTo1080, "up_to1080"),
            (VideoQuality::UpTo720, "up_to720"),
            (VideoQuality::UpTo480, "up_to480"),
            (VideoQuality::AudioOnly, "audio_only"),
            (VideoQuality::Mp3, "mp3"),
        ] {
            let written = serde_json::to_string(&quality).expect("it should serialise");
            assert_eq!(written, format!("\"{name}\""), "{quality:?}");
            let read: VideoQuality = serde_json::from_str(&written).expect("it should read back");
            assert_eq!(read, quality);
        }
    }

    /// A settings file written before this field existed still loads.
    #[test]
    fn an_older_settings_file_gets_the_best_quality() {
        let settings: Settings = serde_json::from_str("{}").expect("every field has a default");
        assert_eq!(settings.video_quality, VideoQuality::Best);
    }
    use super::*;

    fn request(url: &str) -> DownloadRequest {
        DownloadRequest { url: url.into(), ..Default::default() }
    }

    fn with_mirrors(mirrors: &[&str]) -> DownloadRequest {
        DownloadRequest {
            url: "https://example.invalid/a.bin".into(),
            mirrors: mirrors.iter().map(|m| (*m).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn http_mirrors_are_accepted() {
        assert!(
            with_mirrors(&["https://b.invalid/a.bin", "http://c.invalid/a.bin"]).validate().is_ok()
        );
    }

    #[test]
    fn a_mirror_must_be_an_http_address_even_from_the_command_line() {
        // Unlike the main address, which may be a magnet or an sftp URL.
        // A mirror contributes byte ranges over HTTP, so there is no sense
        // in which either of those could be one.
        for wrong in ["magnet:?xt=urn:btih:abc", "sftp://b.invalid/a.bin", "file:///C:/a.bin", ""] {
            let request = with_mirrors(&[wrong]);
            assert!(request.validate().is_err(), "{wrong} should be refused");
            assert!(
                request.validate_with(true).is_err(),
                "{wrong} should be refused from the command line too"
            );
        }
    }

    #[test]
    fn there_is_a_ceiling_on_how_many_mirrors_may_be_given() {
        // Each costs a probe and two sampled windows before the download
        // starts, so an unbounded list is an unbounded wait.
        let many: Vec<String> =
            (0..=MAX_MIRRORS).map(|n| format!("https://m{n}.invalid/a.bin")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(with_mirrors(&refs[..MAX_MIRRORS]).validate().is_ok());
        assert!(with_mirrors(&refs).validate().is_err());
    }

    #[test]
    fn only_http_urls_are_accepted() {
        assert!(request("https://example.invalid/a.bin").validate().is_ok());
        assert!(request("http://example.invalid/a.bin").validate().is_ok());

        // A download engine has no business reading local files or decoding
        // payloads carried in the URL.
        for hostile in [
            "file:///C:/Windows/System32/config/SAM",
            "data:text/plain;base64,QUJD",
            "blob:https://example.invalid/abc",
            "ftp://example.invalid/a.bin",
            "javascript:alert(1)",
            "",
        ] {
            assert!(request(hostile).validate().is_err(), "{hostile} should be refused");
        }
    }

    #[test]
    fn the_scheme_check_is_case_insensitive() {
        // Otherwise "FILE://" walks straight past it.
        assert!(request("HTTPS://example.invalid/a.bin").validate().is_ok());
    }

    #[test]
    fn settings_written_by_an_older_build_keep_their_values() {
        // Exactly the shape found on a real machine: four fields, written
        // before the rest existed. Values that differ from the defaults, so
        // the test can tell kept from reset — browser integration off is the
        // one that matters, since silently switching it back on undoes the
        // user's kill switch.
        let old = r#"{
            "browser_integration": false,
            "post_action": "shutdown",
            "post_action_countdown_secs": 30,
            "min_takeover_bytes": 1048576
        }"#;
        let settings: Settings = serde_json::from_str(old).expect("an older file must still load");

        assert!(!settings.browser_integration, "a switched-off integration must stay off");
        assert_eq!(settings.post_action, PostActionSetting::Shutdown);
        assert_eq!(settings.post_action_countdown_secs, 30);
        assert_eq!(settings.min_takeover_bytes, 1 << 20);

        // And the fields it never had take their defaults.
        let defaults = Settings::default();
        assert_eq!(settings.max_concurrent_downloads, defaults.max_concurrent_downloads);
        assert_eq!(settings.resume_on_start, defaults.resume_on_start);
        assert_eq!(settings.speed_limit_bytes_per_sec, 0);
    }

    #[test]
    fn an_empty_settings_object_is_the_defaults() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn a_field_from_a_newer_build_is_ignored_rather_than_fatal() {
        // A downgrade should keep what it understands.
        let newer = r#"{"browser_integration": false, "some_future_setting": 7}"#;
        let settings: Settings = serde_json::from_str(newer).unwrap();
        assert!(!settings.browser_integration);
    }

    #[test]
    fn a_browser_may_not_hand_over_a_file_transfer_address() {
        // It would carry credentials in the URL, and let a web page reach
        // servers inside a network the browser itself could not.
        for url in [
            "ftp://user:pass@fileserver.internal/secrets.zip",
            "ftps://fileserver.internal/a.bin",
            "sftp://root@10.0.0.1/etc/shadow",
        ] {
            assert!(request(url).validate().is_err(), "{url} should be refused from a browser");
            assert!(
                request(url).validate_with(true).is_ok(),
                "{url} should be allowed from the app"
            );
        }
    }

    #[test]
    fn a_magnet_link_is_accepted_from_anywhere() {
        // Clicking a magnet on a page is how torrents normally start. It
        // names a swarm by hash, carries no credentials, and reaches nothing
        // the browser could not reach itself, so it is not gated the way an
        // ftp address is.
        let link = "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056";
        assert!(request(link).validate().is_ok());
        assert!(request(link).validate_with(true).is_ok());
        assert!(request("MAGNET:?xt=urn:btih:abc").validate().is_ok());
    }

    #[test]
    fn only_the_app_may_name_a_torrent_file_on_this_machine() {
        // From a browser this would be a page choosing which local file this
        // process opens.
        for path in [r"D:\downloads\ubuntu.torrent", "ubuntu.torrent", r"\nas\share\a.torrent"] {
            assert!(request(path).validate().is_err(), "{path} should be refused from a browser");
            assert!(
                request(path).validate_with(true).is_ok(),
                "{path} should be allowed from the app"
            );
        }
    }

    #[test]
    fn a_torrent_extension_does_not_smuggle_a_scheme_past_the_check() {
        // The trap: testing the extension alone accepts anything at all that
        // happens to end in `.torrent`, scheme and all.
        for hostile in [
            "file:///C:/Windows/System32/config/SAM.torrent",
            "javascript:alert(1)/x.torrent",
            "data:application/x-bittorrent;base64,ZDg6.torrent",
            "blob:https://example.invalid/a.torrent",
        ] {
            assert!(
                request(hostile).validate_with(true).is_err(),
                "{hostile} should be refused even from the app"
            );
        }
    }

    #[test]
    fn allowing_file_transfer_does_not_allow_everything_else() {
        for url in [
            "file:///C:/Windows/System32/config/SAM",
            "data:text/plain;base64,AAAA",
            "javascript:alert(1)",
            "\\\\server\\share\\file",
        ] {
            assert!(request(url).validate_with(true).is_err(), "{url} should still be refused");
        }
        assert!(request("FILE:///C:/secret").validate().is_err());
        assert!(request("JavaScript:alert(1)").validate().is_err());
    }

    #[test]
    fn a_filename_must_be_a_leaf_not_a_path() {
        let mut req = request("https://example.invalid/a.bin");
        req.filename = Some("report.pdf".into());
        assert!(req.validate().is_ok());

        for hostile in ["../../evil.exe", r"..\..\evil.exe", "/etc/passwd", r"C:\Windows\x.dll"] {
            req.filename = Some(hostile.into());
            assert!(req.validate().is_err(), "{hostile} should be refused");
        }
    }

    #[test]
    fn the_protocol_carries_no_destination_directory() {
        // A structural guarantee rather than a validation rule: if the request
        // cannot express a directory, no amount of cunning in a web page can
        // make the engine write to one.
        let json = serde_json::to_string(&request("https://example.invalid/a.bin")).unwrap();
        for forbidden in ["dir", "path", "directory", "output", "dest"] {
            assert!(!json.contains(forbidden), "request should not carry {forbidden}: {json}");
        }
    }

    #[test]
    fn absurd_lengths_are_refused() {
        let mut req = request(&format!("https://example.invalid/{}", "a".repeat(9000)));
        assert!(req.validate().is_err());
        req = request("https://example.invalid/a.bin");
        req.filename = Some("x".repeat(600));
        assert!(req.validate().is_err());
    }

    #[test]
    fn a_browser_cannot_supply_a_login() {
        // A page that could name a username and password could aim this
        // app's credential handling at a server of its choosing and watch
        // what it sent. Refused, not ignored, so nobody is left believing
        // a login was used.
        let mut req = request("https://example.invalid/a.bin");
        req.username = Some("me".into());
        req.password = Some("hunter2".into());

        let refused = req.validate_with(false).unwrap_err();
        assert!(refused.contains("browser cannot supply"), "{refused}");
        // The app may, which is the whole point of the field.
        assert!(req.validate_with(true).is_ok());
    }

    #[test]
    fn a_request_never_prints_what_it_was_told_in_confidence() {
        // The cookies were always documented as never logged while a
        // derived `Debug` quietly disagreed; one tracing line carrying a
        // request would have put a session cookie in a log file.
        let mut req = request("https://example.invalid/a.bin");
        req.cookies = Some("session=abcdef".into());
        req.password = Some("hunter2".into());
        req.username = Some("me".into());

        let shown = format!("{req:?}");
        assert!(!shown.contains("abcdef"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
        // Whether they are set is the part worth debugging, so it stays.
        assert!(shown.contains("cookies: \"<set>\""), "{shown}");
        assert!(shown.contains("password: \"<set>\""), "{shown}");
        // A username is not a secret, and hiding it would make a wrong one
        // impossible to spot.
        assert!(shown.contains("me"), "{shown}");
    }

    #[test]
    fn deciding_a_torrent_s_files_is_not_a_browser_s_to_make() {
        let asking = Request::ChooseTorrentFiles { id: JobId(1), files: vec![0] };
        assert_eq!(asking.local_only(), Some("manage queues"));
    }

    #[test]
    fn a_status_from_before_torrents_still_reads() {
        // Every field added to `JobStatus` has to be optional on the wire,
        // or an older client's saved or in-flight status stops parsing.
        let old = serde_json::json!({
            "id": 1, "url": "https://example.invalid/a.bin", "filename": "a.bin",
            "output_dir": "D:\\Downloads", "state": "running",
            "downloaded": 10, "bytes_per_sec": 1.0, "connections": 2,
        });
        let status: JobStatus = serde_json::from_value(old).unwrap();
        assert!(status.torrent.is_none());
    }

    #[tokio::test]
    async fn frames_round_trip() {
        let original = Request::Enqueue(request("https://example.invalid/a.bin"));
        let framed = encode(&original, MAX_FRAME_BYTES).unwrap();

        let mut cursor = std::io::Cursor::new(framed);
        let decoded: Request = read_frame(&mut cursor, MAX_FRAME_BYTES).await.unwrap();
        match decoded {
            Request::Enqueue(req) => assert_eq!(req.url, "https://example.invalid/a.bin"),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_oversized_length_prefix_is_refused_before_allocating() {
        // A hostile prefix claiming 4 GiB must not become a 4 GiB allocation.
        let mut framed = u32::MAX.to_le_bytes().to_vec();
        framed.extend_from_slice(b"{}");
        let mut cursor = std::io::Cursor::new(framed);

        let outcome: Result<Request, _> = read_frame(&mut cursor, MAX_FRAME_BYTES).await;
        assert!(matches!(outcome, Err(ProtocolError::FrameTooLarge { .. })), "got {outcome:?}");
    }

    #[tokio::test]
    async fn a_truncated_frame_is_reported_not_hung() {
        let mut framed = 64u32.to_le_bytes().to_vec();
        framed.extend_from_slice(b"only a few bytes");
        let mut cursor = std::io::Cursor::new(framed);

        let outcome: Result<Request, _> = read_frame(&mut cursor, MAX_FRAME_BYTES).await;
        assert!(matches!(outcome, Err(ProtocolError::Truncated)), "got {outcome:?}");
    }

    #[tokio::test]
    async fn malformed_json_is_an_error_not_a_panic() {
        let body = b"{ this is not json }";
        let mut framed = (body.len() as u32).to_le_bytes().to_vec();
        framed.extend_from_slice(body);
        let mut cursor = std::io::Cursor::new(framed);

        let outcome: Result<Request, _> = read_frame(&mut cursor, MAX_FRAME_BYTES).await;
        assert!(matches!(outcome, Err(ProtocolError::Malformed(_))), "got {outcome:?}");
    }

    #[test]
    fn encoding_refuses_to_build_an_oversized_frame() {
        let huge = Request::Enqueue(DownloadRequest {
            url: format!("https://example.invalid/{}", "a".repeat(2000)),
            ..Default::default()
        });
        assert!(matches!(encode(&huge, 256), Err(ProtocolError::FrameTooLarge { .. })));
    }

    #[test]
    fn cookies_are_omitted_from_the_wire_when_absent() {
        // They are a secret; the shape should not even hint at them unless set.
        let json = serde_json::to_string(&request("https://example.invalid/a.bin")).unwrap();
        assert!(!json.contains("cookies"), "{json}");
    }
}
