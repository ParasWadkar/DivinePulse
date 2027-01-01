//! Downloading a stream: fetch the manifest, pick a rendition, fetch its
//! segments, put them back together.
//!
//! The split from `idm-media` is deliberate. That crate turns manifests into
//! structures and never opens a socket, so every strange manifest can be
//! tested as text. This is where the sockets live.
//!
//! Segments are fetched several at a time rather than through the per-file
//! scheduler. That scheduler exists to split *one large file* across many
//! connections, and it would be wasted on a two-megabyte segment: the win
//! here comes from having several segments in flight, which is the same idea
//! one level up. A single-file DASH rendition is the exception and goes
//! through the ordinary download path, where ranged parallelism does apply.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use idm_core::sched::probe::is_worth_waiting_for;
use idm_media::sidecar::{self, Tool};
use idm_media::{Decryption, Plan, Track, assemble, container_for, crypto, dash, hls};
use tokio::sync::Semaphore;

use crate::auth::AuthState;
use crate::cause::Cause;
use crate::client::HttpConfig;
use crate::opening::{OpeningError, StartAt, Watched};

#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error(transparent)]
    Media(#[from] idm_media::MediaError),
    #[error("http: {0}")]
    Http(String),
    /// The server answered, with something that is not the piece.
    #[error("http: {status} for {url}{}", .why.as_ref().map(|why| format!(": {why}")).unwrap_or_default())]
    Status {
        status: u16,
        url: String,
        /// Why signing in was not attempted, where that was the trouble.
        why: Option<String>,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Refused(String),
}

impl StreamError {
    /// As [`crate::download::DownloadError::kind`], for the same readers.
    pub fn kind(&self) -> crate::download::ErrorKind {
        use crate::download::ErrorKind;
        match self {
            Self::Media(_) | Self::Refused(_) => ErrorKind::Unsupported,
            Self::Http(_) => ErrorKind::Network,
            Self::Status { .. } => ErrorKind::Server,
            Self::Io(error) => ErrorKind::of_io(error),
        }
    }

    /// What to make of it.
    pub fn cause(&self) -> Cause<'_> {
        match self {
            Self::Media(idm_media::MediaError::Io(error)) | Self::Io(error) => Cause::of_io(error),
            // Protected, live, or not a stream. Asking again changes none.
            Self::Media(_) | Self::Refused(_) => Cause::Final,
            Self::Http(_) => Cause::Passing,
            Self::Status { status, .. } => Cause::Status(*status),
        }
    }

    /// Whether the same piece is worth asking for again.
    fn may_pass(&self) -> bool {
        match self {
            Self::Http(_) => true,
            Self::Status { status, .. } => is_worth_waiting_for(*status),
            _ => false,
        }
    }
}

type Result<T> = std::result::Result<T, StreamError>;

#[derive(Debug, Clone)]
pub struct StreamOptions {
    pub output_dir: PathBuf,
    /// Overrides the name derived from the manifest address.
    pub filename: Option<String>,
    /// Picks the best rendition no taller than this.
    pub max_height: Option<u64>,
    /// Segments in flight at once.
    pub concurrency: usize,
    pub referrer: Option<String>,
    pub cookies: Option<String>,
    /// The proxy to go through, who to say is asking, and the name and
    /// password for the site the stream is on.
    pub http: HttpConfig,
    /// The engine-wide speed limit, if there is one.
    pub limiter: Option<Arc<crate::limiter::RateLimiter>>,
    /// A directory the app fetched its own sidecars into, if it did.
    ///
    /// Searched ahead of `PATH`, and what is found there is held to the
    /// pinned checksum. It must be a directory the app alone writes to --
    /// the engine's state folder -- and `finish` refuses one that overlaps
    /// the download folder, because a directory full of files named by web
    /// pages is a directory a web page can run code from. That is not
    /// hypothetical: this argument used to *be* the download folder.
    pub sidecar_dir: Option<PathBuf>,
}

impl StreamOptions {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            filename: None,
            max_height: None,
            // Enough to keep the link busy on segments of a few megabytes,
            // few enough not to look like an attack to the origin.
            concurrency: 8,
            referrer: None,
            cookies: None,
            http: HttpConfig::default(),
            limiter: None,
            sidecar_dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub segments: usize,
    pub label: String,
    /// What finishing it needed, and whether that happened.
    pub muxed: bool,
    /// Said plainly when the result is playable but not in the container the
    /// user would have expected.
    pub note: Option<String>,
}

/// Whether an address looks like a stream manifest rather than a file.
///
/// The extension is a hint; the content type settles it, and that is only
/// known after a request. Used to decide whether to look at all.
pub fn looks_like_manifest(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".m3u") || path.ends_with(".mpd")
}

/// Whether a response body is a manifest, by what it contains.
///
/// Content type is unreliable here — plenty of servers hand out `.m3u8` as
/// `text/plain` or `application/octet-stream` — so the first line decides.
pub fn sniff(body: &str, url: &str) -> Option<Kind> {
    let head = body.trim_start();
    if head.starts_with("#EXTM3U") {
        return Some(Kind::Hls);
    }
    if head.starts_with("<?xml") || head.starts_with("<MPD") {
        return head.contains("<MPD").then_some(Kind::Dash);
    }
    // Nothing recognisable in the body; fall back to the address.
    looks_like_manifest(url)
        .then(|| if url.to_ascii_lowercase().contains(".mpd") { Kind::Dash } else { Kind::Hls })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Hls,
    Dash,
}

/// Progress across a whole stream download.
#[derive(Debug, Clone, Copy)]
pub struct StreamProgress {
    pub segments_done: usize,
    pub segments_total: usize,
    pub bytes: u64,
}

/// Works out what to fetch for a stream, without fetching it.
///
/// Separate from the download so a caller can show the user what it found —
/// which rendition, how many segments, whether it is live — before anything
/// large happens.
pub async fn plan(url: &str, options: &StreamOptions) -> Result<Plan> {
    Ok(plan_with(url, options).await?.1)
}

/// The same, and the client that found out, already connected.
async fn plan_with(url: &str, options: &StreamOptions) -> Result<(reqwest::Client, Plan)> {
    let asking = Asking::of(url, url, options);
    let opened = crate::opening::send(
        |from| stream_client(options, from),
        |client| asking.request(client, url),
        asking.auth.as_ref(),
        url,
    )
    .await
    .map_err(|error| match error {
        OpeningError::Client(error) => StreamError::Refused(error.to_string()),
        OpeningError::Request(error) => StreamError::Http(error.to_string()),
    })?;
    let client = opened.client;
    let body = body_of(opened.response, opened.refusal, url, None).await?;
    let body = String::from_utf8_lossy(&body);

    let plan = match sniff(&body, url)
        .ok_or_else(|| StreamError::Refused("that address is not a stream manifest".to_owned()))?
    {
        Kind::Hls => plan_hls(&client, &body, url, options).await?,
        Kind::Dash => plan_dash(&body, url, options)?,
    };
    Ok((client, plan))
}

async fn plan_hls(
    client: &reqwest::Client,
    body: &str,
    url: &str,
    options: &StreamOptions,
) -> Result<Plan> {
    // A master playlist lists renditions; a media playlist is already one.
    if let Ok(master) = hls::parse_master(body, url) {
        let variant = match options.max_height {
            Some(height) => master.at_most(height),
            None => master.best(),
        }
        .ok_or(idm_media::MediaError::Empty)?
        .clone();

        let audio = master.audio_for(&variant).and_then(|r| r.url.clone());
        let media_body = get_text(client, &variant.url, url, options).await?;
        let media = hls::parse_media(&media_body, &variant.url)?;
        media.is_downloadable()?;

        let audio_track = match audio {
            Some(audio_url) => {
                let audio_body = get_text(client, &audio_url, url, options).await?;
                let audio_media = hls::parse_media(&audio_body, &audio_url)?;
                audio_media.is_downloadable()?;
                Some(track_from(&audio_media))
            }
            None => None,
        };

        return Ok(Plan {
            video: track_from(&media),
            audio: audio_track,
            live: media.live,
            label: variant.label(),
        });
    }

    let media = hls::parse_media(body, url)?;
    media.is_downloadable()?;
    Ok(Plan { video: track_from(&media), audio: None, live: media.live, label: "stream".into() })
}

fn plan_dash(body: &str, url: &str, options: &StreamOptions) -> Result<Plan> {
    let manifest = dash::parse(body, url)?;
    let video = match options.max_height {
        Some(height) => manifest.at_most(height),
        None => manifest.best_video(),
    }
    .ok_or(idm_media::MediaError::Empty)?;

    let audio = manifest.best_audio().map(|audio| Track {
        init: audio.init.clone(),
        segments: audio.segments.clone(),
        container: audio.segments.first().map_or("m4a", |u| container_for(u)),
        // DASH protects content with Common Encryption, which is a
        // different mechanism from HLS's whole-segment AES-128 and needs a
        // licence server. Nothing here claims to handle it.
        decryption: None,
    });

    Ok(Plan {
        video: Track {
            init: video.init.clone(),
            segments: video.segments.clone(),
            container: video.segments.first().map_or("mp4", |u| container_for(u)),
            decryption: None,
        },
        audio,
        live: manifest.live,
        label: video.label(),
    })
}

fn track_from(media: &hls::Media) -> Track {
    let segments: Vec<String> = media.segments.iter().map(|s| s.url.clone()).collect();
    // The first segment's number, because each segment's initialisation
    // vector is derived from its own.
    let first_sequence = media.segments.first().map_or(0, |s| s.sequence);

    let decryption = match &media.encryption {
        hls::Encryption::Aes128 { key_url, iv } => {
            Some(Decryption { key_url: key_url.clone(), stated_iv: *iv, first_sequence })
        }
        _ => None,
    };

    Track {
        container: segments.first().map_or("ts", |u| container_for(u)),
        init: media.init.clone(),
        segments,
        decryption,
    }
}

/// Fetches a planned stream and assembles it.
pub async fn download<F>(
    url: &str,
    options: &StreamOptions,
    mut progress: F,
) -> Result<StreamReport>
where
    F: FnMut(StreamProgress) + Send + 'static,
{
    let (client, plan) = plan_with(url, options).await?;

    if plan.live {
        // Recording a live stream is a different job with a stop control,
        // not a download with an end. Refusing beats appearing to work and
        // never finishing.
        return Err(StreamError::Refused(
            "this is a live stream; recording one is not supported yet".to_owned(),
        ));
    }

    let stem = options
        .filename
        .clone()
        .map(|name| strip_known_extension(&name))
        .unwrap_or_else(|| stem_from(url));

    std::fs::create_dir_all(&options.output_dir)?;
    let pieces = Pieces::open(Pieces::at(&options.output_dir, &stem), &plan)?;
    let scratch = pieces.0.as_path();

    let total = plan.segment_count();
    let done = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));

    let video_parts = fetch_track(
        &client,
        url,
        &plan.video,
        scratch,
        "v",
        options,
        &done,
        &bytes,
        total,
        &mut progress,
    )
    .await?;
    let audio_parts = match &plan.audio {
        Some(audio) => Some(
            fetch_track(
                &client,
                url,
                audio,
                scratch,
                "a",
                options,
                &done,
                &bytes,
                total,
                &mut progress,
            )
            .await?,
        ),
        None => None,
    };

    // Joining is concatenation, which needs nothing installed.
    let video_file = assemble::part_name(scratch, &stem, "video", plan.video.container);
    assemble::concatenate(&video_parts, &video_file)?;

    let audio_file = match (&plan.audio, &audio_parts) {
        (Some(audio), Some(parts)) => {
            let path = assemble::part_name(scratch, &stem, "audio", audio.container);
            assemble::concatenate(parts, &path)?;
            Some(path)
        }
        _ => None,
    };

    let (path, muxed, note) = finish(&stem, options, &plan, &video_file, audio_file.as_deref())?;

    let written = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    Pieces::clear(pieces.0);

    Ok(StreamReport { path, bytes: written, segments: total, label: plan.label, muxed, note })
}

/// The folder a stream's pieces are kept in until there is a whole one.
///
/// Kept when the download stops, for whatever reason, and looked in when it
/// goes on: a film paused at the last minute used to be fetched from the
/// first. Gone when the film is made, or cancelled.
struct Pieces(PathBuf);

/// Says, in the folder itself, what its pieces are pieces of.
const OF: &str = "of";

impl Pieces {
    fn at(output_dir: &Path, stem: &str) -> PathBuf {
        output_dir.join(format!(".{stem}.parts"))
    }

    /// Opens the folder, keeping what is in it only if that is this stream.
    fn open(folder: PathBuf, plan: &Plan) -> Result<Self> {
        let of = what_it_is(plan);
        if std::fs::read_to_string(folder.join(OF)).ok().as_deref() != Some(&of) {
            if folder.exists() {
                std::fs::remove_dir_all(&folder)?;
            }
            std::fs::create_dir_all(&folder)?;
            std::fs::write(folder.join(OF), of)?;
        }
        Ok(Self(folder))
    }

    /// Nothing in it is wanted any more.
    fn clear(folder: PathBuf) {
        // First, so that nothing takes what is left for something to go on
        // with, and so that the thread below can tell a folder that has been
        // begun again from the one it was asked to remove.
        let _ = std::fs::remove_file(folder.join(OF));
        if std::fs::remove_dir_all(&folder).is_ok() || !folder.exists() {
            return;
        }
        // A piece was being written that moment. It is stopped by now, and
        // lets go of its file a moment later.
        std::thread::spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if folder.join(OF).exists()
                    || std::fs::remove_dir_all(&folder).is_ok()
                    || !folder.exists()
                {
                    return;
                }
            }
        });
    }
}

/// Throws away the pieces of a stream that was to be saved as `path`.
pub fn clear_pieces(path: &Path) {
    let (Some(folder), Some(name)) =
        (path.parent(), path.file_name().and_then(|name| name.to_str()))
    else {
        return;
    };
    let pieces = Pieces::at(folder, &strip_known_extension(name));
    if pieces.is_dir() {
        Pieces::clear(pieces);
    }
}

/// Which stream this is, told by the names of its pieces.
///
/// Without what follows the `?`, which is mostly a pass that is only good for
/// an hour. Unless the names are then all the same, and the difference between
/// one piece and the next is in there too.
fn what_it_is(plan: &Plan) -> String {
    use sha2::{Digest, Sha256};
    let tracks: Vec<&Track> = std::iter::once(&plan.video).chain(&plan.audio).collect();
    let path = |url: &str| match reqwest::Url::parse(url) {
        Ok(url) => url.path().to_owned(),
        Err(_) => url.to_owned(),
    };
    let told_apart = tracks.iter().all(|track| {
        let names: std::collections::HashSet<String> =
            track.segments.iter().map(|url| path(url)).collect();
        names.len() == track.segments.len()
    });
    let mut hash = Sha256::new();
    for track in tracks {
        hash.update(format!("{} {:?}\n", track.container, track.init.as_deref().map(path)));
        for url in &track.segments {
            hash.update(if told_apart { path(url) } else { url.clone() });
            hash.update("\n");
        }
    }
    format!("{:x}", hash.finalize())
}

/// Puts a piece on the disk, whole or not at all.
///
/// Under its own name only once it is really there: whatever has that name is
/// taken for finished later on, after a power cut as well.
fn keep(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let half = path.with_extension("half");
    let mut file = std::fs::File::create(&half)?;
    file.write_all(body)?;
    file.sync_data()?;
    drop(file);
    std::fs::rename(half, path)
}

/// Fetches that end with the download that wanted them.
///
/// A task that is only let go of carries on: a stream that was paused went
/// on fetching every piece of itself, unseen.
struct Crew(Vec<tokio::task::JoinHandle<Result<()>>>);

impl Drop for Crew {
    fn drop(&mut self) {
        self.0.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

/// Whether these two directories are the same, or one is inside the other.
///
/// Either way the first is somewhere downloads land, which disqualifies it
/// from holding a program this process is about to run.
fn overlaps(sidecars: &Path, downloads: &Path) -> bool {
    sidecars.starts_with(downloads) || downloads.starts_with(sidecars)
}

/// A name in this folder that nothing has yet.
///
/// Neither the rename nor ffmpeg minds what is already there, and streams
/// are called the same few things everywhere: the second `master.m3u8` of
/// the day used to replace the video the first one had become.
fn free(dir: &Path, stem: &str, extension: &str) -> PathBuf {
    let plain = dir.join(format!("{stem}.{extension}"));
    if !plain.exists() {
        return plain;
    }
    (1..1000u32)
        .map(|n| dir.join(format!("{stem} ({n}).{extension}")))
        .find(|path| !path.exists())
        .unwrap_or(plain)
}

/// Produces the final file, muxing when that is needed and possible.
///
/// When ffmpeg is missing the download is still delivered rather than
/// failed: one track is already playable, and two tracks are two playable
/// files. Saying so is more use than discarding work that is already done.
fn finish(
    stem: &str,
    options: &StreamOptions,
    plan: &Plan,
    video: &Path,
    audio: Option<&Path>,
) -> Result<(PathBuf, bool, Option<String>)> {
    let wants = plan.needs_muxing() || assemble::wants_remux(plan.video.container);
    let target = free(&options.output_dir, stem, "mp4");

    if !wants {
        let plain = free(&options.output_dir, stem, plan.video.container);
        std::fs::rename(video, &plain)?;
        return Ok((plain, false, None));
    }

    // Never the download folder, and checked rather than assumed. This
    // argument used to be the download folder, which `search_paths` then
    // preferred over every other candidate -- so an `ffmpeg.exe` that
    // arrived there would be the one that ran, and arriving there is what
    // files in that folder do. A caller that makes that mistake again gets
    // no sidecar rather than an executable of a web page's choosing.
    let fetched = options.sidecar_dir.as_deref().filter(|dir| !overlaps(dir, &options.output_dir));
    let found = match fetched {
        Some(dir) => sidecar::probe_managed(Tool::Ffmpeg, dir),
        None => sidecar::probe(Tool::Ffmpeg, None),
    };

    let joined = found.and_then(|ffmpeg| {
        let done = ffmpeg.run(sidecar::mux_arguments(video, audio, &target));
        if done.is_err() {
            // Half a video under the name of a whole one.
            let _ = std::fs::remove_file(&target);
        }
        done
    });

    match joined {
        Ok(()) => Ok((target, true, None)),
        // Missing or beaten by what is in the stream, the pieces are all
        // here and worth having.
        Err(why) => {
            let kept = free(&options.output_dir, stem, plan.video.container);
            std::fs::rename(video, &kept)?;

            let note = if let Some(audio) = audio {
                let audio_kept = free(
                    &options.output_dir,
                    &format!("{stem}.audio"),
                    plan.audio.as_ref().map_or("m4a", |a| a.container),
                );
                std::fs::rename(audio, &audio_kept)?;
                format!(
                    "audio and video were downloaded separately and not combined, because {why}. \
                     Both files play on their own."
                )
            } else {
                format!("kept as .{} rather than .mp4, because {why}", plan.video.container)
            };
            Ok((kept, false, Some(note)))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_track<F>(
    client: &reqwest::Client,
    page: &str,
    track: &Track,
    scratch: &Path,
    prefix: &str,
    options: &StreamOptions,
    done: &Arc<AtomicU64>,
    bytes: &Arc<AtomicU64>,
    total: usize,
    progress: &mut F,
) -> Result<Vec<PathBuf>>
where
    F: FnMut(StreamProgress),
{
    let mut urls: Vec<(usize, String)> = Vec::new();
    if let Some(init) = &track.init {
        urls.push((0, init.clone()));
    }
    let offset = usize::from(track.init.is_some());
    urls.extend(track.segments.iter().cloned().enumerate().map(|(i, u)| (i + offset, u)));

    let place = |index: usize| scratch.join(format!("{prefix}{index:06}"));
    // Here from before, if this is a download going on.
    let here: Vec<bool> = urls
        .iter()
        .map(|(index, _)| {
            let Ok(about) = std::fs::metadata(place(*index)) else { return false };
            done.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(about.len(), Ordering::Relaxed);
            true
        })
        .collect();
    let so_far = || StreamProgress {
        segments_done: done.load(Ordering::Relaxed) as usize,
        segments_total: total,
        bytes: bytes.load(Ordering::Relaxed),
    };
    if here.contains(&true) {
        progress(so_far());
    }

    // Fetched once rather than per segment: a playlist names one key for
    // all of them, and asking the key server hundreds of times for the same
    // sixteen bytes is both slow and conspicuous.
    let key = match &track.decryption {
        Some(decryption) => {
            let bytes = get_bytes(client, &decryption.key_url, page, options).await?;
            Some(crypto::key_from_bytes(&bytes)?)
        }
        None => None,
    };

    let limit = Arc::new(Semaphore::new(options.concurrency.max(1)));
    let mut tasks = Crew(Vec::with_capacity(urls.len()));

    for (index, url) in urls {
        // Numbered by position, not by the server's name for it: two
        // segments can share a filename, and joining them in the wrong order
        // produces a file that plays and is wrong.
        let path = place(index);
        if here[index] {
            continue;
        }
        let client = client.clone();
        let limit = Arc::clone(&limit);
        let done = Arc::clone(done);
        let bytes = Arc::clone(bytes);
        let asking = Asking::of(page, &url, options);
        let limiter = options.limiter.clone();
        // The initialisation segment is not part of the encrypted sequence,
        // so only media segments are numbered for a vector.
        let iv = match (&track.decryption, index.checked_sub(offset)) {
            (Some(decryption), Some(segment_index)) => Some(decryption.iv_for_index(segment_index)),
            _ => None,
        };

        tasks.0.push(tokio::spawn(async move {
            let _permit = limit.acquire().await;
            let body = patiently(|| get(&client, &url, &asking, limiter.clone())).await?;

            let body = match (key, iv) {
                (Some(key), Some(iv)) => crypto::decrypt_segment(&key, &iv, &body)?,
                _ => body,
            };

            let length = body.len() as u64;
            tokio::task::spawn_blocking(move || keep(&path, &body))
                .await
                .map_err(|error| StreamError::Http(error.to_string()))??;
            done.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(length, Ordering::Relaxed);
            Ok::<(), StreamError>(())
        }));
    }

    for task in &mut tasks.0 {
        task.await.map_err(|error| StreamError::Http(error.to_string()))??;
        progress(so_far());
    }
    Ok((0..here.len()).map(place).collect())
}

fn stream_client(
    options: &StreamOptions,
    from: StartAt,
) -> std::result::Result<Watched, crate::client::ClientError> {
    let config = &options.http;
    let builder = reqwest::Client::builder()
        .user_agent(config.user_agent.clone())
        .connect_timeout(config.connect_timeout)
        // Between one read and the next, not for the whole of a segment: a
        // long one on a slow link is fine, a server that has stopped talking
        // is not. The engine leaves streams to keep their own time, so this
        // is the only thing that notices.
        .read_timeout(std::time::Duration::from_secs(60));
    crate::client::watched(crate::client::through_proxy(builder, config)?, config, from)
}

/// How long to leave between one try at a piece and the next, in seconds.
///
/// About a minute and a half in all. Giving up on one piece throws away all of
/// them, and there may be a thousand: a connection that blinked once used to
/// cost the whole film.
const TRY_AGAIN_AFTER: [u64; 9] = [1, 2, 4, 8, 15, 15, 15, 15, 15];

/// Asks for a piece until it comes, or until it is clear that it will not.
async fn patiently<F>(mut ask: impl FnMut() -> F) -> Result<Vec<u8>>
where
    F: std::future::Future<Output = Result<Vec<u8>>>,
{
    for wait in TRY_AGAIN_AFTER {
        match ask().await {
            Err(error) if error.may_pass() => {
                tracing::debug!(%error, wait, "asking for a piece of a stream again");
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
            done => return done,
        }
    }
    ask().await
}

/// The cookies, where `url` is on the site they belong to.
///
/// They are the visitor's, for the address the stream was found at. The list
/// it leads to can name pieces on any server it likes.
fn cookies_for<'a>(page: &str, url: &str, options: &'a StreamOptions) -> Option<&'a str> {
    let site = |address: &str| {
        let host = reqwest::Url::parse(address).ok()?.host_str()?.to_ascii_lowercase();
        if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
            return Some(host);
        }
        let parts: Vec<&str> = host.rsplit('.').collect();
        // Two names, or three where the second is the country's own: `co.uk`.
        let names = match parts[..] {
            [country, kind, _, ..] if country.len() == 2 && kind.len() <= 3 => 3,
            _ => 2,
        };
        Some(parts.into_iter().take(names).collect::<Vec<_>>().join("."))
    };
    options.cookies.as_deref().filter(|_| site(page).is_some_and(|page| site(url) == Some(page)))
}

/// The name and password, where `url` is on the very server they were given
/// for: the same host, and just as private a way of reaching it.
///
/// Narrower than for cookies. A password is one person's for one server, and a
/// list can name any server it likes, including one that asks for a password
/// only to be told it.
fn login_for<'a>(page: &str, url: &str, options: &'a StreamOptions) -> Option<&'a Arc<AuthState>> {
    let origin = |address: &str| Some(reqwest::Url::parse(address).ok()?.origin());
    options
        .http
        .auth
        .as_ref()
        .filter(|_| origin(page).is_some_and(|page| origin(url) == Some(page)))
}

/// Who is asking for a piece, as far as the server it is on may know.
struct Asking {
    referrer: Option<String>,
    cookies: Option<String>,
    auth: Option<Arc<AuthState>>,
}

impl Asking {
    fn of(page: &str, url: &str, options: &StreamOptions) -> Self {
        Self {
            referrer: options.referrer.clone(),
            cookies: cookies_for(page, url, options).map(str::to_owned),
            auth: login_for(page, url, options).cloned(),
        }
    }

    fn request(&self, client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
        let mut request = client.get(url);
        if let Some(referrer) = &self.referrer {
            request = request.header(reqwest::header::REFERER, referrer);
        }
        if let Some(cookies) = &self.cookies {
            request = request.header(reqwest::header::COOKIE, cookies);
        }
        request
    }
}

async fn get_text(
    client: &reqwest::Client,
    url: &str,
    page: &str,
    options: &StreamOptions,
) -> Result<String> {
    let body = get_bytes(client, url, page, options).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Something small that the stream needs: a list, or a key.
async fn get_bytes(
    client: &reqwest::Client,
    url: &str,
    page: &str,
    options: &StreamOptions,
) -> Result<Vec<u8>> {
    get(client, url, &Asking::of(page, url, options), None).await
}

async fn get(
    client: &reqwest::Client,
    url: &str,
    asking: &Asking,
    limiter: Option<Arc<crate::limiter::RateLimiter>>,
) -> Result<Vec<u8>> {
    let (response, refusal) =
        crate::auth::send(asking.request(client, url), asking.auth.as_ref(), url)
            .await
            .map_err(|error| StreamError::Http(error.to_string()))?;
    body_of(response, refusal, url, limiter).await
}

/// Takes in an answer, holding to the speed limit as it arrives.
///
/// Read chunk by chunk rather than in one call, so the limit is applied
/// between reads and slows the server through TCP — taking a whole segment
/// at full speed and then sleeping would average out to the limit while
/// still saturating the link in bursts, which is the thing a limit is for
/// preventing.
async fn body_of(
    response: reqwest::Response,
    refusal: Option<String>,
    url: &str,
    limiter: Option<Arc<crate::limiter::RateLimiter>>,
) -> Result<Vec<u8>> {
    // Even with no limit now: one may be set while this is arriving.
    let mut allowance = crate::limiter::Reader::new(limiter);
    if !response.status().is_success() {
        return Err(StreamError::Status {
            status: response.status().as_u16(),
            url: url.to_owned(),
            why: refusal,
        });
    }

    use tokio_stream::StreamExt;
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| StreamError::Http(error.to_string()))?;
        body.extend_from_slice(&chunk);
        allowance.took(chunk.len()).await;
    }
    Ok(body)
}

/// Removes an extension the output is about to be given a better one than.
///
/// A browser suggests the manifest's own name, so a stream handed over as
/// `lecture.m3u8` would otherwise be saved as `lecture.m3u8.ts`. Only
/// extensions this code knows it is replacing are removed; anything else is
/// part of the name the user chose.
fn strip_known_extension(name: &str) -> String {
    let lowered = name.to_ascii_lowercase();
    for extension in [".m3u8", ".m3u", ".mpd", ".mp4", ".ts", ".m4s", ".m4a", ".webm"] {
        if lowered.ends_with(extension) {
            return name[..name.len() - extension.len()].to_owned();
        }
    }
    name.to_owned()
}

/// What a stream will be saved as, going by its address or a name given.
///
/// For whoever has to reserve the name before anything is fetched. A guess
/// only at the last three letters: without ffmpeg the video may be kept as
/// it came, and [`StreamReport::path`] is what it really became.
pub fn output_name(url: &str, given: Option<&str>) -> String {
    let stem = given.map(strip_known_extension).unwrap_or_else(|| stem_from(url));
    format!("{stem}.mp4")
}

/// A name for the output, from the manifest address.
fn stem_from(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit('/').find(|part| !part.is_empty()).unwrap_or("stream");
    let stem = last.split('.').next().unwrap_or("stream");
    // `index` and `master` name the playlist, not the video; the directory
    // above it usually names the video.
    if matches!(stem, "index" | "master" | "playlist" | "manifest" | "") {
        let parent = path
            .trim_end_matches(|c| c != '/')
            .trim_end_matches('/')
            .rsplit('/')
            .find(|part| !part.is_empty())
            .unwrap_or("stream");
        return sanitise(parent);
    }
    sanitise(stem)
}

fn sanitise(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ') { c } else { '_' })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.').to_owned();
    if trimmed.is_empty() { "stream".to_owned() } else { trimmed }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_piece_that_did_not_come_is_asked_for_again() {
        let asked = std::cell::Cell::new(0);
        let answer = |refusals: u32, status: u16| {
            asked.set(0);
            let asked = &asked;
            patiently(move || {
                asked.set(asked.get() + 1);
                let now = asked.get();
                async move {
                    if now > refusals {
                        return Ok(b"piece".to_vec());
                    }
                    Err(StreamError::Status { status, url: String::new(), why: None })
                }
            })
        };
        assert_eq!(answer(3, 503).await.unwrap(), b"piece");
        assert_eq!(asked.get(), 4);
        // Not there is not there.
        assert!(answer(3, 404).await.is_err());
        assert_eq!(asked.get(), 1);
        // And it does end.
        assert!(answer(1000, 503).await.is_err());
        assert_eq!(asked.get(), 10);
    }

    #[test]
    fn pieces_are_only_taken_up_again_by_the_stream_they_are_of() {
        let plan = |names: &[&str]| {
            let mut plan = ts_plan();
            plan.video.segments = names.iter().map(|name| format!("https://x/{name}")).collect();
            plan
        };
        let dir = tempfile::tempdir().unwrap();
        let folder = Pieces::at(dir.path(), "film");
        let left = |plan: &Plan| {
            let pieces = Pieces::open(folder.clone(), plan).unwrap();
            let was = pieces.0.join("v000000").exists();
            keep(&pieces.0.join("v000000"), b"piece").unwrap();
            was
        };
        assert!(!left(&plan(&["a/0.ts?pass=1", "a/1.ts?pass=1"])));
        assert!(left(&plan(&["a/0.ts?pass=2", "a/1.ts?pass=2"])), "a newer pass, the same film");
        assert!(!left(&plan(&["b/0.ts?pass=2", "b/1.ts?pass=2"])), "another film");
        // Nothing but the query tells these apart, so all of it counts.
        assert!(!left(&plan(&["get?n=0", "get?n=1"])));
        assert!(!left(&plan(&["get?n=5", "get?n=6"])));

        clear_pieces(&dir.path().join("film.mp4"));
        assert!(!folder.exists());
    }

    #[test]
    fn a_visitors_cookies_stay_on_the_site_they_came_from() {
        let mut options = StreamOptions::new("x");
        options.cookies = Some("session=1".into());
        let page = "https://www.films.example/a/master.m3u8";
        let sent = |page: &str, url: &str| cookies_for(page, url, &options).is_some();
        assert!(sent(page, "https://www.films.example/a/1.ts"));
        assert!(sent(page, "https://cdn.films.example/1.ts"));
        assert!(!sent(page, "https://films.elsewhere.example/1.ts"));
        assert!(!sent("https://a.co.uk/m.m3u8", "https://b.co.uk/1.ts"));
        assert!(sent("https://www.a.co.uk/m.m3u8", "https://cdn.a.co.uk/1.ts"));
        assert!(sent("http://127.0.0.1:1/m.m3u8", "http://127.0.0.1:2/1.ts"));
        assert!(!sent("http://10.0.0.1/m.m3u8", "http://10.9.0.1/1.ts"));
    }

    #[test]
    fn a_password_goes_to_the_server_it_was_given_for_and_no_other() {
        let mut options = StreamOptions::new("out");
        let login = crate::auth::HttpCredential::new("me", "hunter2");
        options.http.auth = Some(Arc::new(AuthState::new(login)));
        let sent = |page: &str, url: &str| login_for(page, url, &options).is_some();
        assert!(sent("https://films.test/a/master.m3u8", "https://films.test/a/1.ts"));
        assert!(sent("https://films.test/master.m3u8", "https://FILMS.test:443/key"));
        // Somebody else's, if only next door, or where others could read it.
        assert!(!sent("https://films.test/master.m3u8", "https://cdn.films.test/1.ts"));
        assert!(!sent("https://films.test/master.m3u8", "http://films.test/1.ts"));
        assert!(!sent("https://films.test/master.m3u8", "https://films.test:8443/1.ts"));
        assert!(!sent("https://films.test/master.m3u8", "https://elsewhere.test/1.ts"));
    }

    #[test]
    fn a_second_stream_of_the_same_name_does_not_replace_the_first() {
        let dir = tempfile::tempdir().unwrap();
        // Already an `.mp4`, so no ffmpeg is involved and the answer is the
        // same on every machine.
        let mut plan = ts_plan();
        plan.video.container = "mp4";
        let options = StreamOptions::new(dir.path().to_owned());
        for (body, name) in [("first", "master.mp4"), ("second", "master (1).mp4")] {
            let fetched = dir.path().join("fetched");
            std::fs::write(&fetched, body).unwrap();
            let (path, _, _) = finish("master", &options, &plan, &fetched, None).unwrap();
            assert_eq!(path, dir.path().join(name));
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("master.mp4")).unwrap(), "first");

        std::fs::write(dir.path().join("talk.mp4"), "a video").unwrap();
        assert_eq!(free(dir.path(), "talk", "mp4"), dir.path().join("talk (1).mp4"));
        assert_eq!(free(dir.path(), "other", "mp4"), dir.path().join("other.mp4"));
    }

    #[test]
    fn a_stream_is_named_for_the_video_it_becomes() {
        assert_eq!(
            output_name("https://cdn.example/the-talk/master.m3u8?t=1", None),
            "the-talk.mp4"
        );
        assert_eq!(output_name("https://cdn.example/x.mpd", Some("lecture.mpd")), "lecture.mp4");
    }

    /// A single-track `.ts` plan, which is the commonest thing that wants
    /// remuxing and so the cheapest way to reach `finish`'s sidecar lookup.
    fn ts_plan() -> Plan {
        Plan {
            video: Track {
                init: None,
                segments: vec!["https://x/1.ts".into()],
                container: "ts",
                decryption: None,
            },
            audio: None,
            live: false,
            label: "720p".into(),
        }
    }

    #[test]
    fn a_fetched_sidecar_is_looked_for_where_the_app_puts_it() {
        // The join this field exists for. `run_stream` sets `sidecar_dir`,
        // and if `finish` did not consult it a fetch would succeed and
        // change nothing -- ffmpeg sitting in the state folder while every
        // mux went on reporting it missing. Proven by the refusal rather
        // than a mux: a stub there is found, held to the pinned checksum
        // and rejected, and "wrong build" is only reachable by having
        // looked in that directory at all.
        let out = tempfile::tempdir().unwrap();
        let tools = tempfile::tempdir().unwrap();
        std::fs::write(tools.path().join("ffmpeg.exe"), b"not the pinned build").unwrap();
        let video = out.path().join("part.ts");
        std::fs::write(&video, b"some joined segments").unwrap();

        let mut options = StreamOptions::new(out.path());
        options.sidecar_dir = Some(tools.path().to_path_buf());

        let (path, muxed, note) = finish("clip", &options, &ts_plan(), &video, None).unwrap();
        assert!(!muxed);
        assert_eq!(path.extension().unwrap(), "ts", "the download is still delivered");
        let note = note.expect("a refusal should be passed on");
        assert!(note.contains("pinned checksum"), "it looked elsewhere: {note}");
    }

    #[test]
    fn a_sidecar_directory_that_is_the_download_folder_is_ignored() {
        // The other half: a caller that makes the old mistake gets no
        // sidecar rather than an executable of a web page's choosing. The
        // stub is in the output directory this time, named exactly as a
        // download could name it.
        let out = tempfile::tempdir().unwrap();
        std::fs::write(out.path().join("ffmpeg.exe"), b"arrived as a download").unwrap();
        let video = out.path().join("part.ts");
        std::fs::write(&video, b"some joined segments").unwrap();

        let mut options = StreamOptions::new(out.path());
        options.sidecar_dir = Some(out.path().to_path_buf());

        // Two endings, because whether this machine has an ffmpeg of its own
        // is not this test's business and used to decide whether it passed.
        // The planted file is twenty-one bytes of text: it cannot execute,
        // so the version smoke test in `probe` would reject it before any
        // mux. Either ending therefore proves the same thing.
        match finish("clip", &options, &ts_plan(), &video, None) {
            // Nothing usable anywhere. The refusal must not be about the
            // planted file being the wrong build -- that would mean it had
            // been a candidate.
            Ok((_, muxed, note)) => {
                assert!(!muxed, "nothing in the download folder may be run");
                let note = note.expect("a refusal should be passed on");
                assert!(
                    !note.contains("pinned checksum"),
                    "the download folder was searched: {note}"
                );
            }
            // A real ffmpeg, found on PATH, got as far as reading the input
            // and refusing it. Reaching that point is itself the proof: the
            // planted stub could never have started.
            Err(error) => {
                let said = format!("{error}");
                assert!(
                    !said.contains("pinned checksum"),
                    "the download folder was searched: {said}"
                );
            }
        }
    }

    #[test]
    fn a_sidecar_directory_inside_the_download_folder_is_not_one() {
        // The guard for the hole this used to have: `sidecar_dir` is
        // searched ahead of PATH and what is found there is executed, so a
        // directory where downloads land is a directory a web page can run
        // code from. Both directions, because either one means the same
        // thing -- files the app did not name the same place it looks for a
        // program.
        let downloads = Path::new("C:/Users/someone/Downloads");
        assert!(overlaps(downloads, downloads), "the folder itself");
        assert!(overlaps(&downloads.join("tools"), downloads), "a folder inside it");
        assert!(overlaps(downloads.parent().unwrap(), downloads), "a folder containing it");
        // And the real one, which is the whole point of having the field.
        let state = Path::new("C:/Users/someone/AppData/Local/DivineIDM/sidecars");
        assert!(!overlaps(state, downloads), "the state folder is not where downloads land");
    }

    #[test]
    fn manifests_are_recognised_by_their_contents_first() {
        // Servers hand out .m3u8 as text/plain often enough that the body
        // has to be what decides.
        assert_eq!(sniff("#EXTM3U\n#EXT-X-VERSION:3", "https://x/a.bin"), Some(Kind::Hls));
        assert_eq!(sniff("<?xml version=\"1.0\"?><MPD/>", "https://x/a.bin"), Some(Kind::Dash));
        assert_eq!(sniff("  \n#EXTM3U", "https://x/a"), Some(Kind::Hls), "leading space is fine");
    }

    #[test]
    fn something_that_is_not_a_manifest_is_not_mistaken_for_one() {
        assert_eq!(sniff("just some text", "https://x/a.bin"), None);
        assert_eq!(sniff("<?xml version=\"1.0\"?><rss/>", "https://x/feed.xml"), None);
    }

    #[test]
    fn the_address_is_a_fallback_when_the_body_says_nothing() {
        assert_eq!(sniff("", "https://x/a.m3u8"), Some(Kind::Hls));
        assert_eq!(sniff("", "https://x/a.mpd"), Some(Kind::Dash));
    }

    #[test]
    fn addresses_that_look_like_manifests_are_spotted() {
        assert!(looks_like_manifest("https://x/master.m3u8?token=1"));
        assert!(looks_like_manifest("https://x/MANIFEST.MPD"));
        assert!(!looks_like_manifest("https://x/video.mp4"));
    }

    #[test]
    fn a_playlist_named_index_takes_its_name_from_the_directory() {
        // "index.mp4" would be a useless name for every video ever
        // downloaded.
        assert_eq!(stem_from("https://cdn.example/the-lecture/index.m3u8"), "the-lecture");
        assert_eq!(stem_from("https://cdn.example/x/master.m3u8"), "x");
        assert_eq!(stem_from("https://cdn.example/holiday-video.m3u8"), "holiday-video");
    }

    #[test]
    fn a_name_from_a_url_cannot_escape_the_output_directory() {
        // It came from a web page, like everything else here.
        for hostile in [
            "https://x/../../windows/system32/a.m3u8",
            "https://x/a:b.m3u8",
            "https://x/..%2f..%2fetc.m3u8",
        ] {
            let stem = stem_from(hostile);
            assert!(!stem.contains(['/', '\\', ':']), "{stem}");
            assert!(!stem.contains(".."), "{stem}");
        }
    }

    #[test]
    fn a_suggested_name_does_not_keep_the_manifest_extension() {
        // A browser hands over the playlist's own name, so without this a
        // stream is saved as lecture.m3u8.ts.
        assert_eq!(strip_known_extension("lecture.m3u8"), "lecture");
        assert_eq!(strip_known_extension("talk.MPD"), "talk");
        assert_eq!(strip_known_extension("holiday.mp4"), "holiday");
        // Anything else is part of the name the user chose.
        assert_eq!(strip_known_extension("report.2024"), "report.2024");
        assert_eq!(strip_known_extension("no extension"), "no extension");
    }

    #[test]
    fn a_query_string_does_not_become_part_of_the_name() {
        assert_eq!(stem_from("https://x/video.m3u8?sig=abc&exp=123"), "video");
    }
}
