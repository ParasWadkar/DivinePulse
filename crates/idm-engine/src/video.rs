//! Fetching the video behind a page, by handing the page to yt-dlp.
//!
//! A video page is not a file. The engine's own path probes an address,
//! finds no length and no ranges, and correctly refuses -- there is nothing
//! there to fetch in parallel. What the person wanted is the video the page
//! is about, and working out which of a site's dozen stream URLs that is,
//! for a thousand sites that each change quarterly, is yt-dlp's whole job.
//! Ghost Downloader reaches the same conclusion and accepts yt-dlp tasks
//! rather than writing extractors; so does this.
//!
//! `Tool::YtDlp` has been in the sidecar list since sidecars existed --
//! fetchable, pinned, checksummed, version-probed -- and nothing ever ran
//! it. This is what runs it.
//!
//! # Only when it is already there
//!
//! Nothing here installs anything. If yt-dlp has not been fetched -- in
//! Settings, deliberately, like ffmpeg -- this reports that and the
//! download fails with the refusal it would have had anyway. A download
//! manager that silently downloads a program in order to perform a download
//! is not a trade anybody agreed to.
//!
//! # Parsing its progress
//!
//! `--progress-template` with a prefix of our own, one line at a time, and
//! never the human progress bar: the bar redraws with carriage returns and
//! is explicitly not a format to parse. The field names come from yt-dlp's
//! own progress hook -- `downloaded_bytes` is always there while a download
//! runs, `total_bytes` and `total_bytes_estimate` may each be absent, and
//! anything absent renders as `NA` rather than being omitted, which is why
//! the parser treats `NA` as "not known" rather than as a number it failed
//! to read.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use idm_ipc::protocol::VideoQuality;
use idm_media::sidecar::{self, Tool};
use tokio::io::{AsyncBufReadExt, BufReader};

/// The marker our progress lines start with.
///
/// yt-dlp writes plenty else to stdout -- the destination, post-processing,
/// warnings -- so the lines meant for us say so instead of being recognised
/// by shape.
const MARKER: &str = "idmprogress";

/// What yt-dlp prints for a template field it has no value for.
const UNKNOWN: &str = "NA";

/// The marker on the line that says what the file will be called.
const NAMED: &str = "idmname ";

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("{0}")]
    Missing(String),
    /// Installed by this app, and older than the build it now runs.
    #[error("{0}")]
    Outdated(String),
    /// YouTube, without anything to run its script with.
    #[error("{0}")]
    NeedsDeno(String),
    /// It asked for a person, and there is only this program to answer.
    #[error("{0}")]
    Suspected(String),
    #[error("yt-dlp failed: {0}")]
    Failed(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// How far along a fetch is.
///
/// `total` is an `Option` and not a zero, because "no total" and "a total of
/// nothing" want opposite things drawn: a bar that cannot be drawn versus an
/// empty one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Bytes a second, as yt-dlp measures it.
    pub speed: Option<u64>,
    pub finished: bool,
}

/// What came back.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub path: PathBuf,
    pub bytes: u64,
}

/// One progress line, or `None` for any other output.
///
/// Split rather than parsed with a regular expression so a line with a
/// field missing is still read as far as it goes: yt-dlp is not a stable
/// interface, and a download that keeps working with no progress bar is a
/// better failure than one that stops because a number moved.
pub fn read_progress(line: &str) -> Option<Progress> {
    let rest = line.trim().strip_prefix(MARKER)?;
    let mut fields = rest.split_whitespace();
    let status = fields.next()?;
    let downloaded = number(fields.next()?)?;
    // Whichever of the two totals it has, preferring the real one. An
    // estimate is still worth a progress bar; being told the size twice,
    // once as a guess, is not worth refusing to draw one.
    let exact = number(fields.next().unwrap_or(UNKNOWN));
    let estimate = number(fields.next().unwrap_or(UNKNOWN));
    let speed = number(fields.next().unwrap_or(UNKNOWN));
    Some(Progress { downloaded, total: exact.or(estimate), speed, finished: status == "finished" })
}

fn number(field: &str) -> Option<u64> {
    if field == UNKNOWN || field.is_empty() {
        return None;
    }
    // yt-dlp prints byte counts as integers, but a float here would be the
    // sort of thing that changes in a release, so take the whole part.
    field.split('.').next()?.parse().ok()
}

/// What to fetch, and what the page needed in order to be read.
///
/// A struct rather than six parameters, and the referrer and the cookies
/// are the reason it exists. The engine has carried both since the browser
/// extension did -- a video behind a sign-in is the ordinary case, not the
/// exotic one -- and this path dropped them on the floor, so handing a page
/// to yt-dlp lost exactly the credentials that made the page readable. The
/// download then failed with whatever the site shows a stranger, which
/// looks like yt-dlp not supporting the site.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub url: String,
    pub output_dir: PathBuf,
    /// The name to save under, or `None` to take the video's title.
    pub filename: Option<String>,
    pub referrer: Option<String>,
    /// A `Cookie` header value, as the extension and the UI supply it.
    pub cookies: Option<String>,
    /// A yt-dlp format selector, or `None` for whatever yt-dlp picks.
    ///
    /// A string rather than the setting, because deciding what "720p"
    /// means in yt-dlp's format language is this module's job and not the
    /// protocol's -- the protocol says what the person asked for.
    pub format: Option<String>,
    /// Turn the sound into an MP3 once it is here.
    pub mp3: bool,
    /// The language to fetch subtitles in; empty for none. See [`subtitles`].
    pub subtitles: String,
    /// The ffmpeg this engine would use, so yt-dlp uses the same one.
    ///
    /// Not a fix for ffmpeg going unfound: yt-dlp searches its own
    /// directory, and the managed ffmpeg sits beside the managed yt-dlp, so
    /// that case already worked -- measured, not assumed. It is about
    /// *which* ffmpeg. Left to itself yt-dlp falls back to `PATH`, and this
    /// program's own search deliberately prefers a trusted copy over
    /// `PATH` precisely so that "an unrelated ffmpeg somewhere in the
    /// user's environment" cannot silently take over the muxing. Saying so
    /// explicitly gives yt-dlp that same precedence instead of the one we
    /// refused. It also covers the layout where the two are not together:
    /// an ffmpeg bundled beside the app and a yt-dlp fetched into the
    /// state folder are in different directories, and there yt-dlp finds
    /// nothing.
    pub ffmpeg: Option<PathBuf>,
    /// Deno, when there is one. YouTube hides a video's address behind a
    /// script of its own, and without something to run that script yt-dlp
    /// is refused, or offered only some of the versions.
    pub deno: Option<PathBuf>,
    /// Where to send every connection, or `None` for straight out.
    pub proxy: Option<String>,
    /// Which part of it, when not all of it is wanted.
    pub part: Option<Part>,
    /// Bytes a second it is to hold itself to; zero for no limit. Only for
    /// when its connections go somewhere they cannot be limited from here.
    pub limit_bps: u64,
}

impl Wanted {
    pub fn new(url: impl Into<String>, output_dir: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            output_dir: output_dir.into(),
            filename: None,
            referrer: None,
            cookies: None,
            format: None,
            mp3: false,
            subtitles: String::new(),
            ffmpeg: None,
            deno: None,
            proxy: None,
            part: None,
            limit_bps: 0,
        }
    }
}

/// From where to where in a video, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub from: u32,
    /// The end of the video, when nobody said.
    pub to: Option<u32>,
}

/// What stands before the times in an address.
///
/// Kept there because the address is what is written down, carried on from
/// after a restart and asked for again: whatever happens to a download, the
/// part goes with it. A site never sees it, since what comes after a `#` is
/// not sent. A name of its own, for `#t=90` is how a link says where to begin
/// watching, and whoever pastes one wants the whole video.
const PART: &str = "divinepulse-part=";

/// Splits an address from the part of the video it asks for.
pub fn part_of(url: &str) -> (&str, Option<Part>) {
    let Some((address, times)) = url.rsplit_once(&format!("#{PART}")) else { return (url, None) };
    let (from, to) = times.split_once(',').unwrap_or((times, ""));
    let part = from.parse().ok().and_then(|from| match to {
        "" => Some(Part { from, to: None }),
        to => to.parse().ok().filter(|to| *to > from).map(|to| Part { from, to: Some(to) }),
    });
    (address, part)
}

impl Part {
    /// As yt-dlp wants it.
    fn section(self) -> String {
        let to = self.to.map_or_else(|| "inf".to_owned(), |to| to.to_string());
        format!("*{}-{to}", self.from)
    }

    /// For the name of the file. Without it the part would be taken for the
    /// whole video wherever that is here already, and not fetched.
    fn label(self) -> String {
        let clock = |at: u32| {
            let (hours, minutes, seconds) = (at / 3600, at / 60 % 60, at % 60);
            match hours {
                0 => format!("{minutes}.{seconds:02}"),
                _ => format!("{hours}.{minutes:02}.{seconds:02}"),
            }
        };
        match self.to {
            Some(to) => format!("{} to {}", clock(self.from), clock(to)),
            None => format!("from {}", clock(self.from)),
        }
    }
}

/// The arguments for one fetch.
///
/// Built separately from running it so the whole command line is something
/// a test can look at. Nothing is passed through a shell: the address comes
/// from the person and goes in as one argument, where no amount of quoting
/// in it can become a second one.
pub fn arguments(wanted: &Wanted) -> Vec<String> {
    let template = match wanted.filename.as_deref() {
        // An extension yt-dlp chooses, because the container depends on
        // which streams it ends up merging and a name ending `.mp4` on a
        // `.webm` would be a lie this program tells about its own output.
        // A percent sign in a title is a percent sign, and to yt-dlp the
        // start of a field.
        Some(name) => format!("{}.%(ext)s", strip_extension(name).replace('%', "%%")),
        None => match wanted.part {
            Some(part) => format!("%(title)s ({}).%(ext)s", part.label()),
            None => "%(title)s.%(ext)s".to_owned(),
        },
    };

    let mut args = vec![
        // One line per update, never the redrawing bar.
        "--newline".to_owned(),
        "--no-colors".to_owned(),
        // Otherwise it answers in the machine's old code page. A title with
        // a letter that page lacks came back without the letter, naming a
        // file that does not exist; one with a dash came back as something
        // that was not text at all, and a finished video was a failed one.
        "--encoding".to_owned(),
        "utf-8".to_owned(),
        // Without this there is no progress at all. `--print`, below,
        // implies `--quiet`, and quiet silences the progress template
        // along with everything else -- so the download runs, succeeds,
        // and reports nothing from start to finish. The window showed
        // 0 B at 0 B/s for the whole of a six-megabyte fetch and then
        // jumped to done, which is how this was found.
        "--progress".to_owned(),
        "--progress-template".to_owned(),
        format!(
            "download:{MARKER} %(progress.status)s %(progress.downloaded_bytes)s \
             %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s"
        ),
        // A page that is both a video and a playlist means the video. The
        // alternative is that one address quietly becomes ninety downloads.
        "--no-playlist".to_owned(),
        // Where the finished file lands. `-P` rather than an absolute `-o`,
        // because an absolute output template makes yt-dlp ignore `-P` and
        // the two would then disagree about the destination.
        "-P".to_owned(),
        wanted.output_dir.display().to_string(),
        "-o".to_owned(),
        template,
        // The real path, after any merging has renamed it. `--print` alone
        // implies `--simulate`, which would print a name and fetch nothing;
        // `--no-simulate` is what keeps it a download.
        "--no-simulate".to_owned(),
        // What it will be called, before the first byte: until this the row
        // says "watch", which is every video there is.
        "--print".to_owned(),
        format!("before_dl:{NAMED}%(filename)s"),
        "--print".to_owned(),
        "after_move:filepath".to_owned(),
    ];

    // What the browser sent when it loaded the page. Sites that check it do
    // so on the page, not on the stream, so this has to be on the request
    // that does the extracting.
    if let Some(referrer) = &wanted.referrer {
        args.push("--referer".to_owned());
        args.push(referrer.clone());
    }

    // As a header rather than through `--cookies`, because a header is what
    // we have: one `Cookie:` line, from the extension or typed in. Writing
    // it out as a Netscape cookie file would mean inventing a domain, a
    // path and an expiry for every pair and leaving the person's session on
    // disk for yt-dlp to read -- worse on both counts. yt-dlp calls this
    // deprecated and scopes the cookies to the address being downloaded,
    // which is the scoping we would have wanted anyway.
    if let Some(cookies) = &wanted.cookies {
        args.push("--add-header".to_owned());
        args.push(format!("Cookie:{cookies}"));
    }

    // Omitted entirely for the default, rather than spelled out as
    // whatever yt-dlp's default happens to be today: copying it here would
    // freeze a decision that yt-dlp revises as sites change, and the whole
    // reason to hand a page to yt-dlp is that it keeps up and we do not.
    if let Some(format) = &wanted.format {
        args.push("-f".to_owned());
        args.push(format.clone());
    }

    if wanted.mp3 {
        args.push("--extract-audio".to_owned());
        args.push("--audio-format".to_owned());
        args.push("mp3".to_owned());
        // The best of its settings that vary with the sound. The default is
        // noticeably worse than what it is made from.
        args.push("--audio-quality".to_owned());
        args.push("0".to_owned());
        // Its title and who it is by, which is all a player has to show.
        args.push("--embed-metadata".to_owned());
    } else if let Some(languages) = subtitles(&wanted.subtitles) {
        args.push("--write-subs".to_owned());
        // The site's own guess at the words, where nobody has written any.
        // Not with "all": it can guess in a hundred languages.
        if wanted.subtitles != "all" {
            args.push("--write-auto-subs".to_owned());
        }
        args.push("--sub-langs".to_owned());
        args.push(languages);
        if wanted.ffmpeg.is_some() {
            args.push("--convert-subs".to_owned());
            args.push("srt".to_owned());
        }
        // Sites refuse subtitles sooner than they refuse the video, and by
        // default that is the end of both.
        args.push("--ignore-errors".to_owned());
    }

    // The directory, not the file. yt-dlp wants ffprobe from the same
    // place, and giving it the folder lets it find both; naming the ffmpeg
    // binary alone leaves ffprobe to `PATH` again.
    if let Some(ffmpeg) = &wanted.ffmpeg
        && let Some(folder) = ffmpeg.parent()
    {
        args.push("--ffmpeg-location".to_owned());
        args.push(folder.display().to_string());
    }

    // Node as well, which yt-dlp uses only if it finds one and has no Deno:
    // somebody who has it already need not fetch a hundred megabytes more.
    args.push("--js-runtimes".to_owned());
    args.push("node".to_owned());
    if let Some(deno) = &wanted.deno {
        args.push("--js-runtimes".to_owned());
        args.push(format!("deno:{}", deno.display()));
    }

    if let Some(part) = wanted.part {
        args.push("--download-sections".to_owned());
        args.push(part.section());
    }

    if let Some(proxy) = &wanted.proxy {
        args.push("--proxy".to_owned());
        args.push(proxy.clone());
    }
    if wanted.limit_bps > 0 {
        args.push("--limit-rate".to_owned());
        args.push(wanted.limit_bps.to_string());
    }

    // Last, and after `--`, so an address beginning with a dash is an
    // address rather than an option.
    args.push("--".to_owned());
    args.push(wanted.url.clone());
    args
}

/// What to ask yt-dlp for, given a language, or `None` for nothing.
///
/// A site may have only the English of one country, or Chinese in one script,
/// so those count as the language. By name, and not by a pattern for whatever
/// follows the dash: YouTube calls English that it translated from Bengali
/// `en-bn`, has one of those for every language there is, and refuses
/// whoever asks for them all.
pub fn subtitles(language: &str) -> Option<String> {
    let also: &[&str] = match language {
        "" => return None,
        // The replayed chat of a stream is listed among them.
        "all" => return Some("all,-live_chat".to_owned()),
        "en" => &["en-US", "en-GB"],
        "zh" => &["zh-Hans", "zh-Hant", "zh-CN", "zh-TW", "zh-HK"],
        "pt" => &["pt-BR"],
        "es" => &["es-419", "es-MX"],
        _ => &[],
    };
    Some(std::iter::once(&language).chain(also).copied().collect::<Vec<_>>().join(","))
}

/// Whether this could be a language, for something that goes into a pattern.
pub fn is_a_language(text: &str) -> bool {
    text.is_empty()
        || (text.len() <= 12
            && text.split('-').all(|part| {
                (2..=4).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphanumeric())
            }))
}

/// One video of a list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    pub url: String,
    pub title: String,
    /// What the list is called; empty when the site does not say.
    pub list: String,
    /// What to save it as, where that is not left to whatever it turns out
    /// to be.
    pub name: Option<String>,
    /// What tells it from the others, where its address may change.
    pub id: Option<String>,
}

/// How long a site has to say what is in a list.
const LONGEST_LISTING: std::time::Duration = std::time::Duration::from_secs(90);

/// The marker on a line naming one video of a list.
const ITEM: &str = "idmitem ";

/// Whether an address is a list of videos, or a video opened from one.
///
/// By site, because nothing else about an address says so, and asking
/// yt-dlp costs seconds that every other page would wait for nothing.
pub fn is_a_list(url: &str) -> bool {
    let Ok(url) = idm_net::Url::parse(url) else { return false };
    let host = url.host_str().unwrap_or_default().trim_start_matches("www.").to_ascii_lowercase();
    let path = url.path().to_ascii_lowercase();
    match host.as_str() {
        "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be" => {
            url.query_pairs().any(|(key, value)| key == "list" && !value.is_empty())
                || ["/@", "/channel/", "/c/", "/user/"].iter().any(|start| path.starts_with(start))
        }
        "vimeo.com" => ["/showcase/", "/album/", "/channels/"].iter().any(|p| path.starts_with(p)),
        "dailymotion.com" => path.starts_with("/playlist/"),
        "soundcloud.com" => path.contains("/sets/"),
        host => host.ends_with(".bandcamp.com") && path.starts_with("/album/"),
    }
}

/// Whether an address is only a list, with no one video it could mean.
pub fn is_only_a_list(url: &str) -> bool {
    let one = idm_net::Url::parse(url).is_ok_and(|url| {
        url.query_pairs().any(|(key, _)| key == "v")
            || (url.host_str() == Some("youtu.be") && url.path().len() > 1)
    });
    is_a_list(url) && !one
}

fn read_item(line: &str) -> Option<Listed> {
    let mut fields = line.trim().strip_prefix(ITEM)?.split('\t');
    let (url, title) = (fields.next()?, fields.next()?);
    let list = fields.next().filter(|name| *name != UNKNOWN).unwrap_or_default();
    let wanted = url.starts_with("http://") || url.starts_with("https://");
    // What a site says of one that is private or gone. It cannot be fetched,
    // and it has no name to be ticked by.
    let there = !matches!(title, "[Private video]" | "[Deleted video]");
    (wanted && there).then(|| Listed {
        url: url.to_owned(),
        title: if title == UNKNOWN { String::new() } else { title.to_owned() },
        list: list.to_owned(),
        // Until yt-dlp has read its page and says better.
        name: (title != UNKNOWN && !title.is_empty())
            .then(|| format!("{}.mp4", title.replace(['/', '\\'], "-"))),
        id: None,
    })
}

/// The videos of a list, without fetching any of them.
pub async fn list_with(
    program: &Path,
    url: &str,
    deno: Option<&Path>,
    proxy: Option<&str>,
    most: usize,
) -> Result<Vec<Listed>, VideoError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(["--encoding", "utf-8", "--no-colors", "--flat-playlist", "--yes-playlist"])
        .args(["--playlist-end", &most.to_string()])
        .args(["--print", &format!("{ITEM}%(webpage_url,url)s\t%(title)s\t%(playlist_title)s")])
        .args(["--js-runtimes", "node"]);
    if let Some(deno) = deno {
        command.args(["--js-runtimes", &format!("deno:{}", deno.display())]);
    }
    if let Some(proxy) = proxy {
        command.args(["--proxy", proxy]);
    }
    command.args(["--", url]).stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);

    let output =
        tokio::time::timeout(LONGEST_LISTING, command.output()).await.map_err(|_| {
            VideoError::Failed("the site took too long to say what is in that list".into())
        })??;
    let found: Vec<Listed> =
        String::from_utf8_lossy(&output.stdout).lines().filter_map(read_item).collect();
    if found.is_empty() {
        let said: Vec<String> =
            String::from_utf8_lossy(&output.stderr).lines().map(str::to_owned).collect();
        return Err(refusal(&said, || "there are no videos in that list".into()));
    }
    Ok(found)
}

/// Removes what an abandoned fetch of `video` left in its folder.
///
/// The parts yt-dlp was writing, by the names it gives them: the video's own
/// with `.part` or `.ytdl` after it, and each track's with `.f` and the
/// format before the extension. Never the finished video.
pub fn clear_leftovers(video: &Path) {
    let (Some(dir), Some(stem)) =
        (video.parent(), video.file_stem().and_then(|stem| stem.to_str()))
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(|name| is_left_over(name, stem)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn is_left_over(name: &str, stem: &str) -> bool {
    let Some(rest) = name.strip_prefix(stem).and_then(|rest| rest.strip_prefix('.')) else {
        return false;
    };
    let mut parts = rest.split('.');
    let first = parts.next().unwrap_or_default();
    let last = rest.rsplit('.').next().unwrap_or_default();
    let unfinished = last == "part" || last == "ytdl" || last.starts_with("part-Frag");
    let track = first.len() > 1
        && first.starts_with('f')
        && first[1..].starts_with(|c: char| c.is_ascii_digit())
        && parts.next().is_some();
    (unfinished && rest.contains('.')) || track
}

fn strip_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() <= 5 => stem,
        _ => name,
    }
}

/// What to ask yt-dlp for, given what the person chose.
///
/// `None` for `Best`: no `-f` at all, so yt-dlp's own default stands.
///
/// The capped form is `bv*[height<=N]+ba/b[height<=N]/b` -- the best video
/// under the ceiling merged with the best audio; failing that a single
/// combined format under the ceiling, for sites that serve one file; and
/// failing that the best there is. That last fallback is the deliberate
/// part. A video published only at 1080p, asked for at 720p, is fetched at
/// 1080p rather than refused, because a download manager that declines to
/// download a video for being too good is useless, and the other option --
/// worst available -- would answer a request for 720p with 144p.
pub fn selector(quality: VideoQuality) -> Option<String> {
    match quality {
        VideoQuality::Best => None,
        // The audio the site already has, in the container it already has
        // it in. Converting it would need ffmpeg and would re-encode
        // something that was fine.
        VideoQuality::AudioOnly | VideoQuality::Mp3 => Some("ba/b".to_owned()),
        other => other
            .max_height()
            .map(|height| format!("bv*[height<={height}]+ba/b[height<={height}]/b")),
    }
}

/// Runs yt-dlp against `url`, reporting progress, and says where the file
/// landed.
///
/// `program` is taken rather than found so a test can point this at
/// something that behaves like yt-dlp without one being installed.
pub async fn fetch_with(
    program: &Path,
    wanted: &Wanted,
    mut on_progress: impl FnMut(Progress),
    mut on_name: impl FnMut(&str),
) -> Result<Fetched, VideoError> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(arguments(wanted))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Not killed when this is dropped, which is what pausing does. It ends by
    // itself at its next word, with nobody left to say it to, and clears up
    // after itself as it goes. Killed, it would leave everything
    // it unpacks to run behind in the temporary folder every time.
    #[cfg(windows)]
    {
        // No console flashing up behind the window for each fetch.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");

    // Drained on its own task. yt-dlp is chatty on stderr, and a full pipe
    // nobody is reading stops the process rather than the logging.
    let complaints = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut kept = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if kept.len() < 20 {
                kept.push(line);
            }
        }
        kept
    });

    let mut landed: Option<PathBuf> = None;
    let mut seen = Progress { downloaded: 0, total: None, speed: None, finished: false };
    // The picture and the sound come one after the other, each counted from
    // nothing. Counted on instead, so the bar does not fill and start again.
    let mut before = 0;
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if let Some(progress) = read_progress(&line) {
            seen = Progress {
                downloaded: before + progress.downloaded,
                total: progress.total.map(|total| before + total),
                ..progress
            };
            if progress.finished {
                before = seen.downloaded;
            }
            on_progress(seen);
        } else if let Some(path) = line.strip_prefix(NAMED) {
            if let Some(name) = Path::new(path.trim()).file_name().and_then(|name| name.to_str())
                && name != UNKNOWN
            {
                on_name(name);
            }
        } else if !line.trim().is_empty() {
            // The last non-progress line that looks like a path is the one
            // `--print after_move:filepath` wrote. Taken as the last rather
            // than the first, because post-processing can rename the file
            // after it has already been announced.
            let candidate = Path::new(line.trim());
            if candidate.is_absolute() {
                landed = Some(candidate.to_path_buf());
            }
        }
    }

    let status = child.wait().await?;
    let said = complaints.await.unwrap_or_default();
    // Said only once the finished file is in its place, so whatever it was
    // unhappy about after that was not the video.
    if !status.success() && landed.is_none() {
        return Err(refusal(&said, || format!("exit {status}")));
    }

    let path = landed.ok_or_else(|| {
        VideoError::Failed("it finished without saying where it put the file".to_owned())
    })?;
    // The size from disk, not from the progress line: with a merge the
    // finished file is not the sum of what was reported.
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(seen.downloaded);
    // The wrapping of a video with nothing in it, which is what ffmpeg makes
    // of a part past the end and of a site that will not start in the middle.
    // Neither it nor yt-dlp calls that a failure.
    if wanted.part.is_some() && bytes < 2048 {
        let _ = std::fs::remove_file(&path);
        return Err(VideoError::Failed(
            "Nothing came of that part. The video may be shorter than that, or the site only \
             sends it from the beginning."
                .to_owned(),
        ));
    }
    Ok(Fetched { path, bytes })
}

/// What went wrong, from everything it complained about.
fn refusal(said: &[String], otherwise: impl FnOnce() -> String) -> VideoError {
    let why = said
        .iter()
        .rev()
        .find(|line| line.starts_with("ERROR"))
        .or(said.last())
        .cloned()
        .unwrap_or_else(otherwise);
    // The complaint that matters is a warning much further up: by the end it
    // is only "403 Forbidden", which sends nobody to the right place.
    if said.iter().any(|line| line.contains("No supported JavaScript runtime")) {
        return VideoError::NeedsDeno(format!(
            "YouTube needs Deno too: get it in Settings, Video tools. ({why})"
        ));
    }
    if why.contains("not a bot") {
        return VideoError::Suspected(format!(
            "The site suspects a robot: leave it for an hour, then try again. ({why})"
        ));
    }
    // What it says when a site has changed under it, which is what a newer
    // one is for.
    if ["Unable to extract", "please report this issue", "nsig extraction", "Failed to parse JSON"]
        .iter()
        .any(|sign| why.contains(sign))
    {
        return VideoError::Outdated(format!(
            "yt-dlp could not read this page. A newer one may: Settings, Video tools. ({why})"
        ));
    }
    VideoError::Failed(why)
}

/// The managed yt-dlp, or a refusal naming what is missing.
pub fn find(sidecar_dir: &Path) -> Result<PathBuf, VideoError> {
    sidecar::probe_managed(Tool::YtDlp, sidecar_dir).map(|found| found.path).map_err(|error| {
        // There, and not what is pinned. An update of this app does that to
        // every copy fetched before it, and saying "a web page, not a file"
        // about it would be telling somebody to stop trying.
        let ours = sidecar_dir.join(format!("yt-dlp{}", std::env::consts::EXE_SUFFIX));
        if ours.is_file() {
            VideoError::Outdated(format!(
                "yt-dlp needs updating: Settings, Video tools, Update. ({error})"
            ))
        } else {
            VideoError::Missing(error.to_string())
        }
    })
}

/// Deno, if there is one this may use: ours when it is the build we pin, or
/// one already on this machine.
pub fn find_deno(sidecar_dir: &Path) -> Option<PathBuf> {
    sidecar::probe_managed(Tool::Deno, sidecar_dir).ok().map(|found| found.path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_carried_in_the_address() {
        let video = "https://example.com/watch?v=1";
        let part = |times: &str| part_of(&format!("{video}#{PART}{times}")).1;
        assert_eq!(part_of(&format!("{video}#{PART}62,95")).0, video);
        assert_eq!(part("62,95"), Some(Part { from: 62, to: Some(95) }));
        assert_eq!(part("62"), Some(Part { from: 62, to: None }));
        for nonsense in ["", "a,b", "95,62", "5,5", "-1,5", "1,2,3"] {
            assert_eq!(part(nonsense), None, "{nonsense}");
        }
        // Where to begin watching, which is not a wish for less of it.
        for link in ["https://youtu.be/abc#t=62", "https://youtu.be/abc?t=62", video] {
            assert_eq!(part_of(link), (link, None));
        }
    }

    #[test]
    fn a_part_is_asked_for_and_does_not_take_the_name_of_the_whole() {
        let mut wanted = Wanted::new("https://example.com/watch", "D:\\Videos");
        assert!(!arguments(&wanted).contains(&"--download-sections".to_owned()));
        wanted.part = Some(Part { from: 62, to: Some(3700) });
        let args = arguments(&wanted);
        let after =
            |flag: &str| args.iter().position(|a| a == flag).map(|at| args[at + 1].as_str());
        assert_eq!(after("--download-sections"), Some("*62-3700"));
        assert_eq!(after("-o"), Some("%(title)s (1.02 to 1.01.40).%(ext)s"));
        wanted.part = Some(Part { from: 5, to: None });
        assert!(arguments(&wanted).contains(&"*5-inf".to_owned()));
        assert!(arguments(&wanted).contains(&"%(title)s (from 0.05).%(ext)s".to_owned()));
    }

    fn plain() -> Wanted {
        Wanted::new("https://x.invalid/v", "D:/out")
    }

    #[test]
    fn a_progress_line_is_read() {
        let got = read_progress("idmprogress downloading 1024 4096 4096").unwrap();
        assert_eq!(
            got,
            Progress { downloaded: 1024, total: Some(4096), speed: None, finished: false }
        );
        let got = read_progress("idmprogress downloading 1024 NA 4096 1048576.52").unwrap();
        assert_eq!((got.total, got.speed), (Some(4096), Some(1048576)));
    }

    #[test]
    fn a_refusal_for_want_of_deno_says_so() {
        // What a person saw was "HTTP Error 403: Forbidden", which is true
        // and is no help: the way out was in a warning nobody was shown.
        let said = [
            "WARNING: [youtube] No supported JavaScript runtime could be found.".to_owned(),
            "ERROR: unable to download video data: HTTP Error 403: Forbidden".to_owned(),
        ];
        let refused = refusal(&said, String::new);
        assert!(matches!(refused, VideoError::NeedsDeno(_)), "{refused:?}");
        assert!(refused.to_string().contains("403"), "and the reason is kept: {refused}");
    }

    #[test]
    fn it_answers_in_utf_8_and_is_given_what_runs_scripts() {
        let mut wanted = plain();
        wanted.deno = Some("D:/tools/deno.exe".into());
        let args = arguments(&wanted);
        assert!(args.windows(2).any(|pair| pair == ["--encoding", "utf-8"]), "{args:?}");
        assert!(
            args.windows(2).any(|pair| pair == ["--js-runtimes", "deno:D:/tools/deno.exe"]),
            "{args:?}"
        );
    }

    #[test]
    fn it_is_told_where_to_connect_and_how_fast_only_when_there_is_something_to_say() {
        let mut wanted = plain();
        let args = arguments(&wanted);
        assert!(!args.iter().any(|arg| arg == "--proxy" || arg == "--limit-rate"), "{args:?}");
        wanted.proxy = Some("socks5h://127.0.0.1:1".into());
        wanted.limit_bps = 500_000;
        let args = arguments(&wanted);
        assert!(args.windows(2).any(|pair| pair == ["--proxy", "socks5h://127.0.0.1:1"]));
        assert!(args.windows(2).any(|pair| pair == ["--limit-rate", "500000"]));
        assert_eq!(args.last().map(String::as_str), Some("https://x.invalid/v"));
    }

    #[test]
    fn an_mp3_is_made_from_the_sound_alone() {
        let args = arguments(&Wanted {
            format: selector(VideoQuality::Mp3),
            mp3: true,
            subtitles: "en".into(),
            ..plain()
        });
        assert!(args.windows(2).any(|pair| pair == ["-f", "ba/b"]), "{args:?}");
        assert!(args.windows(2).any(|pair| pair == ["--audio-format", "mp3"]));
        assert!(!args.iter().any(|a| a == "--write-subs"), "there is nothing to put them on");
    }

    #[test]
    fn subtitles_are_asked_for_in_the_language_chosen_and_never_cost_the_video() {
        assert!(!arguments(&plain()).iter().any(|a| a == "--write-subs"));
        let asked = |language: &str| {
            arguments(&Wanted { subtitles: language.into(), ffmpeg: Some("f".into()), ..plain() })
        };
        let args = asked("en");
        assert!(args.windows(2).any(|pair| pair == ["--sub-langs", "en,en-US,en-GB"]));
        assert!(args.windows(2).any(|pair| pair == ["--convert-subs", "srt"]));
        for flag in ["--write-subs", "--write-auto-subs", "--ignore-errors"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let args = asked("all");
        assert!(args.windows(2).any(|pair| pair == ["--sub-langs", "all,-live_chat"]));
        assert!(!args.iter().any(|a| a == "--write-auto-subs"), "that would be hundreds");
    }

    #[test]
    fn a_language_is_not_a_pattern() {
        for right in ["", "en", "all", "pt-BR", "zh-Hans", "es-419"] {
            assert!(is_a_language(right), "{right}");
        }
        for wrong in [".*", "e", "en,fr", "en ", "--exec", "en-", "a-very-long-one"] {
            assert!(!is_a_language(wrong), "{wrong}");
        }
    }

    #[test]
    fn a_list_is_told_from_a_video_and_from_everything_else() {
        for (url, list, only) in [
            ("https://www.youtube.com/playlist?list=PL1", true, true),
            ("https://www.youtube.com/watch?v=a&list=PL1", true, false),
            ("https://youtu.be/abc?list=PL1", true, false),
            ("https://www.youtube.com/@somebody/videos", true, true),
            ("https://www.youtube.com/watch?v=a", false, false),
            ("https://soundcloud.com/a/sets/b", true, true),
            ("https://example.com/list?list=1", false, false),
            ("not an address", false, false),
        ] {
            assert_eq!((is_a_list(url), is_only_a_list(url)), (list, only), "{url}");
        }
    }

    #[test]
    fn a_line_about_a_video_is_read_and_one_that_is_gone_is_left_out() {
        let read = read_item("idmitem https://x.invalid/v?a=1\tOne: 100%").unwrap();
        assert_eq!(
            (read.url.as_str(), read.title.as_str()),
            ("https://x.invalid/v?a=1", "One: 100%")
        );
        assert_eq!(read_item("idmitem https://x.invalid/v\tNA").unwrap().title, "");
        assert_eq!(read_item("idmitem https://x.invalid/v\tOne\tMine").unwrap().list, "Mine");
        assert_eq!(read_item("idmitem https://x.invalid/v\tOne\tNA").unwrap().list, "");
        assert_eq!(read_item("idmitem https://x.invalid/v\t[Private video]"), None);
        assert_eq!(read_item("idmitem NA\tOne"), None);
    }

    #[test]
    fn a_percent_sign_in_a_name_stays_one() {
        let wanted = Wanted { filename: Some("100% real.mp4".into()), ..plain() };
        assert!(arguments(&wanted).iter().any(|arg| arg == "100%% real.%(ext)s"));
    }

    #[test]
    fn only_the_unfinished_parts_of_that_video_are_left_overs() {
        for name in [
            "A talk.mp4.part",
            "A talk.f137.mp4.part",
            "A talk.f251-drc.webm",
            "A talk.f137.mp4.ytdl",
            "A talk.f137.mp4.part-Frag12",
        ] {
            assert!(is_left_over(name, "A talk"), "{name}");
        }
        for name in ["A talk.mp4", "A talk.final.mp4", "A talk 2.mp4.part", "A talk.part", "A talk"]
        {
            assert!(!is_left_over(name, "A talk"), "{name}");
        }
    }

    #[test]
    fn a_copy_of_ours_from_before_the_pin_is_outdated_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("yt-dlp{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.path().join(name), b"last year's").unwrap();
        assert!(matches!(find(dir.path()), Err(VideoError::Outdated(_))));
    }

    #[test]
    fn an_unknown_total_is_not_a_total_of_zero() {
        // A live stream has no size. Drawing a full bar, or an empty one,
        // would both be claims nobody measured -- so the total is absent
        // and the caller decides what to show instead.
        let got = read_progress("idmprogress downloading 2048 NA NA").unwrap();
        assert_eq!(got.downloaded, 2048);
        assert_eq!(got.total, None);
    }

    #[test]
    fn an_estimate_counts_when_the_real_total_is_missing() {
        let got = read_progress("idmprogress downloading 10 NA 500").unwrap();
        assert_eq!(got.total, Some(500), "an estimated size still draws a bar");
    }

    #[test]
    fn the_finished_line_says_so() {
        let got = read_progress("idmprogress finished 4096 4096 4096").unwrap();
        assert!(got.finished);
    }

    #[test]
    fn anything_else_yt_dlp_prints_is_not_progress() {
        for line in [
            "[youtube] Extracting URL: https://example.invalid/watch",
            "[download] Destination: C:\\x\\video.mp4",
            "C:\\x\\video.mp4",
            "",
        ] {
            assert!(read_progress(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn a_float_byte_count_is_still_a_byte_count() {
        // Not what it prints today. It is the sort of thing that changes in
        // a release, and losing the progress bar over it would be silly.
        assert_eq!(read_progress("idmprogress downloading 1024.0 NA NA").unwrap().downloaded, 1024);
    }

    #[test]
    fn the_address_cannot_become_an_option() {
        // `--` before it, so a file named like a flag is still a file.
        let args = arguments(&Wanted::new("-oh-dear", "D:/out"));
        let dashes = args.iter().position(|a| a == "--").expect("a -- separator");
        assert_eq!(args[dashes + 1], "-oh-dear");
        assert_eq!(args.len(), dashes + 2, "the address is the last argument");
    }

    #[test]
    fn a_chosen_name_keeps_its_stem_and_lets_yt_dlp_pick_the_container() {
        // The extension depends on which streams get merged, so claiming
        // one up front would be this program lying about its own output.
        let args = arguments(&Wanted { filename: Some("holiday.mp4".to_owned()), ..plain() });
        let template = &args[args.iter().position(|a| a == "-o").unwrap() + 1];
        assert_eq!(template, "holiday.%(ext)s");
    }

    #[test]
    fn a_name_with_no_extension_is_left_alone() {
        let args = arguments(&Wanted { filename: Some("holiday".to_owned()), ..plain() });
        let template = &args[args.iter().position(|a| a == "-o").unwrap() + 1];
        assert_eq!(template, "holiday.%(ext)s");
    }

    #[test]
    fn it_asks_for_one_video_rather_than_a_playlist() {
        // One address quietly becoming ninety downloads is the surprise
        // this avoids.
        let args = arguments(&plain());
        assert!(args.iter().any(|a| a == "--no-playlist"));
    }

    #[test]
    fn progress_is_asked_for_loudly_enough_to_survive_quiet() {
        // `--print` implies `--quiet`, and quiet silences the progress
        // template too. Without `--progress` the only output is the final
        // path: the download works and reports nothing, which looks like a
        // stalled download for as long as it runs.
        let args = arguments(&plain());
        assert!(args.iter().any(|a| a == "--progress"), "{args:?}");
        assert!(args.iter().any(|a| a == "--newline"));
    }

    #[test]
    fn printing_the_path_does_not_turn_the_download_into_a_rehearsal() {
        // `--print` implies `--simulate`, which would print a filename and
        // fetch nothing at all.
        let args = arguments(&plain());
        assert!(args.iter().any(|a| a == "--no-simulate"));
        assert!(args.iter().any(|a| a == "after_move:filepath"));
    }

    #[test]
    fn the_referrer_the_page_needed_is_passed_on() {
        // A site that gates its pages on the referrer gates the page, which
        // is the request yt-dlp makes to find the video at all.
        let args =
            arguments(&Wanted { referrer: Some("https://x.invalid/watch".to_owned()), ..plain() });
        let at = args.iter().position(|a| a == "--referer").expect("a --referer");
        assert_eq!(args[at + 1], "https://x.invalid/watch");
    }

    #[test]
    fn the_cookies_the_page_needed_are_passed_on() {
        // The case this exists for: a video behind a sign-in. Without the
        // cookies yt-dlp is shown whatever a stranger is shown, and the
        // failure reads as yt-dlp not supporting the site.
        let args =
            arguments(&Wanted { cookies: Some("session=abc; lang=en".to_owned()), ..plain() });
        let at = args.iter().position(|a| a == "--add-header").expect("an --add-header");
        assert_eq!(args[at + 1], "Cookie:session=abc; lang=en");
    }

    #[test]
    fn neither_appears_when_there_is_nothing_to_say() {
        // An empty `--referer` is not the same as no referrer, and a bare
        // `Cookie:` header is a request to be treated as signed out by a
        // site that would otherwise not have looked.
        let args = arguments(&plain());
        assert!(!args.iter().any(|a| a == "--referer"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--add-header"), "{args:?}");
    }

    #[test]
    fn credentials_still_cannot_turn_into_options() {
        // Everything added goes before the `--`, so the address stays the
        // last argument and a cookie value starting with a dash is a value.
        let args = arguments(&Wanted {
            referrer: Some("-r".to_owned()),
            cookies: Some("-c".to_owned()),
            ..plain()
        });
        let dashes = args.iter().position(|a| a == "--").expect("a -- separator");
        assert_eq!(args.len(), dashes + 2, "the address is the last argument: {args:?}");
        assert_eq!(args[dashes + 1], "https://x.invalid/v");
    }

    #[test]
    fn yt_dlp_is_pointed_at_the_ffmpeg_this_engine_uses() {
        // The folder rather than the file, because yt-dlp wants ffprobe
        // from the same place and naming only the binary leaves ffprobe to
        // be found on PATH.
        let args = arguments(&Wanted {
            ffmpeg: Some(PathBuf::from("D:/state/sidecars/ffmpeg.exe")),
            ..plain()
        });
        let at = args.iter().position(|a| a == "--ffmpeg-location").expect("a location");
        assert_eq!(args[at + 1], Path::new("D:/state/sidecars").display().to_string());
    }

    #[test]
    fn nothing_is_claimed_about_ffmpeg_when_there_is_none() {
        // An empty `--ffmpeg-location` is not "look as you normally
        // would"; it is a directory that does not exist.
        let args = arguments(&plain());
        assert!(!args.iter().any(|a| a == "--ffmpeg-location"), "{args:?}");
    }

    #[test]
    fn the_default_quality_asks_for_nothing() {
        // yt-dlp's own default, not a copy of it frozen here: the point of
        // handing a page to yt-dlp is that it keeps up with sites and we do
        // not.
        assert_eq!(selector(VideoQuality::Best), None);
        let args = arguments(&plain());
        assert!(!args.iter().any(|a| a == "-f"), "{args:?}");
    }

    #[test]
    fn a_ceiling_caps_the_height_and_still_gets_something() {
        let chosen = selector(VideoQuality::UpTo720).expect("a selector");
        assert!(chosen.contains("height<=720"), "{chosen}");
        // The trailing fallback, which is why a 1080p-only video asked for
        // at 720p is fetched rather than refused.
        assert!(chosen.ends_with("/b"), "{chosen}");
    }

    #[test]
    fn each_ceiling_is_the_height_it_says() {
        for (quality, height) in [
            (VideoQuality::UpTo1080, 1080),
            (VideoQuality::UpTo720, 720),
            (VideoQuality::UpTo480, 480),
        ] {
            let chosen = selector(quality).expect("a selector");
            assert!(chosen.contains(&format!("height<={height}")), "{quality:?}: {chosen}");
        }
    }

    #[test]
    fn audio_only_asks_for_audio_and_does_not_transcode() {
        // `--extract-audio` would need ffmpeg and would re-encode a stream
        // that was already fine, so this takes the audio the site has.
        let chosen = selector(VideoQuality::AudioOnly).expect("a selector");
        assert!(chosen.starts_with("ba"), "{chosen}");
        let args = arguments(&Wanted { format: Some(chosen), ..plain() });
        assert!(!args.iter().any(|a| a == "--extract-audio"), "{args:?}");
    }

    #[test]
    fn the_format_cannot_turn_into_an_option_either() {
        let args = arguments(&Wanted { format: Some("-x".to_owned()), ..plain() });
        let dashes = args.iter().position(|a| a == "--").expect("a -- separator");
        assert_eq!(args.len(), dashes + 2, "{args:?}");
    }
}
