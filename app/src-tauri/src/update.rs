//! Whether a newer DivinePulse has been published.
//!
//! The app is installed from a file somebody downloaded by hand, so without
//! this nothing ever tells them a newer one exists: the window in front of
//! them is the only place that news can arrive.
//!
//! It fetches the installer too, unless told not to, so that by the time the
//! window mentions a new version there is nothing left to wait for. Running it
//! is still one click of the user's: that closes the app, and replacing a
//! program while somebody is using it is not a thing to do behind their back.
//!
//! # What is trusted
//!
//! The installer is not signed, so there is no signature to check. What there
//! is: GitHub states the SHA-256 of every file it hosts, in the same answer
//! that names the file. That answer is only ever fetched over https from one
//! address, the file has to come from this repository's own releases, and it
//! has to match the hash -- when it arrives, and again when it is about to be
//! run, since it may have sat on the disk for a week in between. A release
//! with no hash is mentioned and never fetched. So this trusts GitHub and the
//! account that publishes there, which is exactly what downloading it by hand
//! from the same page would trust.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use idm_engine::proxy::ProxyMode;
use sha2::{Digest, Sha256};

/// Where the releases are published.
///
/// Public because the proxy setting is decided per address -- a script gets
/// asked about the exact URL -- so the caller needs the one this will use.
pub const RELEASES_URL: &str =
    "https://api.github.com/repos/ParasWadkar/DivinePulse/releases/latest";

/// Only ever this host. GitHub's answer names the file to fetch, and that
/// answer is not something to follow anywhere it likes: a body that arrived
/// changed, from a proxy or anything else, could otherwise point the
/// downloader at a stranger's installer. Narrowing it here costs nothing,
/// since this is the one place releases are published from.
///
/// It has to be the repository's *current* name. GitHub forwards requests
/// for an old one, but the addresses in its answer always use the new, so
/// after a rename the check goes on succeeding and offers nothing.
const RELEASE_HOST: &str = "https://github.com/ParasWadkar/DivinePulse/releases/";

/// How long after launch the first look happens.
///
/// Not during startup: opening the window is what the user is waiting for,
/// and this is the least urgent thing the app does.
pub const FIRST_LOOK: Duration = Duration::from_secs(20);

/// How often to look after that.
pub const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// How soon to look again when a new version was found and would not come.
pub const AFTER_A_FAILURE: Duration = Duration::from_secs(60 * 60);

/// The largest installer worth believing in. They are around twelve megabytes;
/// this is only so that a wrong answer cannot fill the disk.
const LARGEST: u64 = 200 * 1024 * 1024;

/// GitHub refuses a request that sends no agent. This one names the program
/// and stops there: who is running it is nobody else's business.
const AGENT: &str = "DivinePulse";

/// A published release newer than the one running.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Available {
    pub version: String,
    pub download_url: String,
    /// What GitHub says the file's SHA-256 is, in lower case. Without one it
    /// is never fetched by the app itself.
    pub sha256: Option<String>,
}

/// How far along a new version is.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Stage {
    /// Published, and not fetched: that is switched off, or cannot be done.
    Found {
        reason: Option<String>,
    },
    Downloading {
        percent: u8,
    },
    /// Here, and what GitHub says it should be.
    Ready,
}

/// A newer version and where it has got to, as the window is told it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Update {
    #[serde(flatten)]
    pub available: Available,
    #[serde(flatten)]
    pub stage: Stage,
}

/// What a check came to.
///
/// Told apart because somebody who pressed a button wants to know which of
/// the two silences they got. The daily check treats the last two alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Newer(Available),
    Latest,
    Unknown,
}

/// Asks GitHub what the newest release is.
///
/// Every failure gives the same answer: nothing to report. No network, a
/// rate limit, a shape that has changed since this was written, a tag that
/// is not a version -- none of them is worth interrupting anybody over. A
/// download manager that nags about its own update check has the balance
/// wrong, and a check that cannot fail quietly becomes a check people turn
/// off.
pub async fn look(running: &str, proxy: &ProxyMode) -> Answer {
    let asked = async {
        let response = client(proxy)?
            .get(RELEASES_URL)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        // `text` and then `serde_json`, rather than reqwest's own `json`: the
        // workspace builds reqwest without that feature, and this is not a
        // reason to turn it on for every crate that shares the binary.
        serde_json::from_str::<serde_json::Value>(&response.text().await.ok()?).ok()
    };
    match asked.await {
        None => Answer::Unknown,
        Some(body) => match read(running, &body) {
            Some(found) => Answer::Newer(found),
            None if body.get("tag_name").is_some() => Answer::Latest,
            None => Answer::Unknown,
        },
    }
}

/// Where installers are kept: with everything else that belongs to the app.
pub fn folder() -> PathBuf {
    idm_ipc::state_dir().join("updates")
}

/// Where a version's installer is kept once it is here.
///
/// `version` has been through [`parse`], so it is digits and dots and cannot
/// name anywhere else.
fn resting_place(folder: &Path, version: &str) -> PathBuf {
    folder.join(format!("DivinePulse_{version}_x64-setup.exe"))
}

/// Fetches an installer and gives back where it is, checked.
///
/// One already here from an earlier run is used if it still matches. Nothing
/// carries on from a partial file: this is twelve megabytes, and it is the
/// one download where half a file of uncertain origin is worth nothing.
pub async fn fetch(
    found: &Available,
    folder: &Path,
    proxy: &ProxyMode,
    progress: impl Fn(u8),
) -> Result<PathBuf, String> {
    let Some(expected) = &found.sha256 else {
        return Err("GitHub did not say what this file should be".into());
    };
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    let ready = resting_place(folder, &found.version);
    if matches(&ready, expected) {
        return Ok(ready);
    }

    let mut response = client(proxy)
        .ok_or("the proxy address is not one this can use")?
        .get(&found.download_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.without_url().to_string())?;
    let total = response.content_length();
    progress(0);

    let part = ready.with_extension("part");
    let fetched = async {
        let mut file = std::fs::File::create(&part).map_err(|error| error.to_string())?;
        let mut hash = Sha256::new();
        let mut got: u64 = 0;
        while let Some(chunk) =
            response.chunk().await.map_err(|error| error.without_url().to_string())?
        {
            got += chunk.len() as u64;
            if got > LARGEST {
                return Err("the file is far larger than an installer".to_owned());
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(|error| error.to_string())?;
            if let Some(total) = total.filter(|total| *total > 0) {
                progress((got * 100 / total).min(100) as u8);
            }
        }
        file.sync_all().map_err(|error| error.to_string())?;
        if format!("{:x}", hash.finalize()) != *expected {
            return Err("what arrived is not the file GitHub published".to_owned());
        }
        drop(file);
        std::fs::rename(&part, &ready).map_err(|error| error.to_string())
    };
    let result = fetched.await;
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result.map(|()| ready)
}

/// Whether the file there is the one that hash belongs to.
fn matches(path: &Path, expected: &str) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).is_ok() && format!("{:x}", hash.finalize()) == expected
}

/// Clears out installers that have done their job.
///
/// Everything but the one named, including the one this very version arrived
/// in: it could not be deleted while it was the thing running.
pub fn tidy(folder: &Path, keep: Option<&str>) {
    let keep = keep.map(|version| resting_place(folder, version));
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        if Some(&path) != keep.as_ref() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Starts the installer over the running app, which should close at once.
///
/// `/P` shows a progress window and asks nothing, `/UPDATE` leaves the
/// shortcuts and associations as they are, and `/R` opens the new version
/// when it is done. The hash is checked again here, against what GitHub said:
/// the file has been lying in a folder any program of this user's can write.
pub fn install(found: &Available, folder: &Path) -> Result<(), String> {
    let installer = resting_place(folder, &found.version);
    let expected = found.sha256.as_deref().unwrap_or_default();
    if !matches(&installer, expected) {
        let _ = std::fs::remove_file(&installer);
        return Err("the downloaded update has changed since it arrived, so it was removed".into());
    }
    std::process::Command::new(&installer)
        .args(["/P", "/UPDATE", "/R"])
        .spawn()
        .map(drop)
        .map_err(|error| format!("the installer would not start: {error}"))
}

/// Picks the release out of GitHub's answer, if there is one worth naming.
///
/// Split from the request so the part with the decisions in it can be tried
/// against a real body without a network.
fn read(running: &str, body: &serde_json::Value) -> Option<Available> {
    // A draft or a pre-release is published to be looked at, not installed.
    for flag in ["draft", "prerelease"] {
        if body.get(flag).and_then(serde_json::Value::as_bool).unwrap_or(false) {
            return None;
        }
    }

    let tag = body.get("tag_name")?.as_str()?;
    if !newer(running, tag) {
        return None;
    }

    // The installer, not the source archives GitHub attaches to every
    // release by itself.
    let (url, asset) = body
        .get("assets")?
        .as_array()?
        .iter()
        .filter_map(|asset| Some((asset.get("browser_download_url")?.as_str()?, asset)))
        .find(|(url, _)| {
            url.starts_with(RELEASE_HOST) && url.to_ascii_lowercase().ends_with(".exe")
        })?;

    Some(Available {
        version: tag.trim().trim_start_matches(['v', 'V']).to_owned(),
        download_url: url.to_owned(),
        sha256: asset.get("digest").and_then(serde_json::Value::as_str).and_then(sha256_of),
    })
}

/// The hash in `sha256:76019f…`, if that is what this is.
fn sha256_of(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// A client that goes the way the user's downloads go.
///
/// Somebody who has told the app to use a proxy has told it for a reason,
/// and a check that quietly went around it would be the one request from
/// this app that did.
fn client(proxy: &ProxyMode) -> Option<reqwest::Client> {
    // https all the way, redirects included: GitHub answers for a release file
    // by sending the caller to another of its addresses. No limit on the whole
    // of it, because an installer on a slow line takes as long as it takes --
    // only on how long it may say nothing.
    let mut builder = reqwest::Client::builder()
        .user_agent(AGENT)
        .https_only(!cfg!(test))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60));
    match proxy {
        ProxyMode::System => {}
        ProxyMode::Direct => builder = builder.no_proxy(),
        ProxyMode::Manual(address) => builder = builder.proxy(reqwest::Proxy::all(address).ok()?),
    }
    builder.build().ok()
}

/// Whether `latest` is a release after `running`.
///
/// Anything that is not plainly a version loses: an unparseable tag is a
/// question this cannot answer, and guessing would mean offering somebody a
/// download on the strength of a string nobody understood.
fn newer(running: &str, latest: &str) -> bool {
    match (parse(running), parse(latest)) {
        (Some(running), Some(latest)) => latest > running,
        _ => false,
    }
}

/// `0.2.1` or `v0.2.1` as the three numbers it is ordered by.
fn parse(tag: &str) -> Option<(u64, u64, u64)> {
    let mut parts = tag.trim().trim_start_matches(['v', 'V']).split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // `0.3` means `0.3.0`. A fourth number, or a `1-rc2` where the patch
    // should be, is not a shape this understands and so is not offered.
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_release_is_newer_and_nothing_else_is() {
        for (running, latest, expected) in [
            ("0.2.1", "0.2.2", true),
            ("0.2.1", "v0.3.0", true),
            ("0.2.1", "1.0.0", true),
            ("0.2.1", "0.2.1", false),
            ("0.2.1", "v0.2.1", false),
            ("0.2.2", "0.2.1", false),
            ("0.3.0", "0.2.9", false),
            // Ten is after nine, which string order would get wrong.
            ("0.9.0", "0.10.0", true),
            ("0.2.1", "0.3", true),
        ] {
            assert_eq!(newer(running, latest), expected, "{running} -> {latest}");
        }
    }

    #[test]
    fn a_tag_nobody_can_read_is_never_newer() {
        for latest in ["", "latest", "v", "0.2.1-rc1", "2026-11-16", "0.2.1.4", "0.x.1", "💥"] {
            assert!(!newer("0.2.1", latest), "{latest:?} was treated as a release");
        }
        // And the same the other way: a running version this cannot parse
        // is not grounds for offering anything either.
        assert!(!newer("nightly", "9.9.9"));
    }

    fn release(tag: &str, asset: &str) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "assets": [
                { "browser_download_url": format!("{RELEASE_HOST}download/{tag}/{asset}") },
            ],
        })
    }

    #[test]
    fn a_newer_release_gives_its_version_and_its_installer() {
        let body = release("v0.3.0", "DivinePulse_0.3.0_x64-setup.exe");
        let found = read("0.2.1", &body).expect("0.3.0 is newer than 0.2.1");
        assert_eq!(found.version, "0.3.0");
        assert!(found.download_url.ends_with("DivinePulse_0.3.0_x64-setup.exe"), "{found:?}");
    }

    #[test]
    fn the_address_github_really_gives_is_accepted() {
        // Spelled out rather than built from `RELEASE_HOST`, which is what
        // every other test here does and why none of them noticed when the
        // repository was renamed and this stopped matching anything.
        let body = serde_json::json!({
            "tag_name": "v0.4.0",
            "assets": [{ "browser_download_url":
                "https://github.com/ParasWadkar/DivinePulse/releases/download/v0.4.0/DivinePulse_0.4.0_x64-setup.exe"
            }],
        });
        assert!(read("0.2.1", &body).is_some());
        assert!(RELEASES_URL.contains("/ParasWadkar/DivinePulse/"));
    }

    /// Serves one body to everybody, on this machine.
    fn serving(body: &'static [u8]) -> String {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                use std::io::Read;
                let mut socket = socket.unwrap();
                let _ = socket.read(&mut [0u8; 4096]);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).and_then(|()| socket.write_all(body));
            }
        });
        format!("http://{address}/setup.exe")
    }

    fn hash_of(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[tokio::test]
    async fn an_installer_is_kept_only_if_it_is_the_one_github_described() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("updates");
        let mut found = Available {
            version: "9.9.9".into(),
            download_url: serving(b"a new version"),
            sha256: Some(hash_of(b"something else")),
        };

        let refused = fetch(&found, &folder, &ProxyMode::Direct, |_| {}).await;
        assert!(refused.unwrap_err().contains("not the file GitHub published"));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0, "and nothing is left to run");

        found.sha256 = None;
        assert!(fetch(&found, &folder, &ProxyMode::Direct, |_| {}).await.is_err());

        found.sha256 = Some(hash_of(b"a new version"));
        let seen = std::sync::atomic::AtomicU8::new(0);
        let note = |percent| seen.store(percent, std::sync::atomic::Ordering::Relaxed);
        let path = fetch(&found, &folder, &ProxyMode::Direct, note).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"a new version");
        assert_eq!(seen.into_inner(), 100);

        // Still there after a restart, so it is not fetched a second time:
        // this address would give nothing.
        found.download_url = "http://127.0.0.1:9/setup.exe".into();
        assert_eq!(fetch(&found, &folder, &ProxyMode::Direct, |_| {}).await, Ok(path));
    }

    /// The one that notices GitHub changing its answer, or the repository
    /// being renamed again. Run by hand: `cargo test -p idm-app -- --ignored`.
    #[tokio::test]
    #[ignore = "asks GitHub, and downloads a real installer"]
    async fn the_real_release_can_be_fetched() {
        let Answer::Newer(found) = look("0.0.1", &ProxyMode::System).await else {
            panic!("GitHub names no release this can use");
        };
        let dir = tempfile::tempdir().unwrap();
        let path = fetch(&found, dir.path(), &ProxyMode::System, |_| {}).await.unwrap();
        assert!(std::fs::read(path).unwrap().starts_with(b"MZ"));
        assert_eq!(look("9999.0.0", &ProxyMode::System).await, Answer::Latest);
    }

    #[test]
    fn an_installer_that_changed_on_the_disk_is_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let found = Available {
            version: "9.9.9".into(),
            download_url: String::new(),
            sha256: Some(hash_of(b"a new version")),
        };
        let path = resting_place(dir.path(), "9.9.9");
        std::fs::write(&path, b"somebody else's program").unwrap();
        assert!(install(&found, dir.path()).unwrap_err().contains("has changed"));
        assert!(!path.exists());
        // No hash is not a hash that matches.
        std::fs::write(&path, b"").unwrap();
        assert!(install(&Available { sha256: None, ..found }, dir.path()).is_err());
    }

    #[test]
    fn installers_that_are_done_with_are_cleared_away() {
        let dir = tempfile::tempdir().unwrap();
        for version in ["0.6.2", "0.7.0"] {
            std::fs::write(resting_place(dir.path(), version), b"x").unwrap();
        }
        tidy(dir.path(), Some("0.7.0"));
        assert!(!resting_place(dir.path(), "0.6.2").exists());
        assert!(resting_place(dir.path(), "0.7.0").exists());
        tidy(dir.path(), None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_a_whole_sha256_counts_as_one() {
        let real = "sha256:76019F64502ca4c71e390fc964aea41d0557f28cd8e9fa16241073636f84ec28";
        assert_eq!(sha256_of(real), Some(real[7..].to_ascii_lowercase()));
        for odd in ["", "sha256:", "sha256:76019f", "sha512:76019f", &real[7..]] {
            assert_eq!(sha256_of(odd), None, "{odd:?}");
        }
    }

    #[test]
    fn the_release_already_running_is_not_offered() {
        assert_eq!(read("0.3.0", &release("v0.3.0", "setup.exe")), None);
    }

    #[test]
    fn a_draft_or_a_prerelease_is_not_offered() {
        for flag in ["draft", "prerelease"] {
            let mut body = release("v0.3.0", "setup.exe");
            body[flag] = serde_json::Value::Bool(true);
            assert_eq!(read("0.2.1", &body), None, "a {flag} was offered");
        }
    }

    #[test]
    fn a_release_with_no_installer_is_not_offered() {
        let body = serde_json::json!({
            "tag_name": "v0.3.0",
            "assets": [
                { "browser_download_url": format!("{RELEASE_HOST}download/v0.3.0/source.zip") },
            ],
        });
        assert_eq!(read("0.2.1", &body), None);
    }

    #[test]
    fn an_installer_hosted_anywhere_else_is_not_offered() {
        // The one that matters: a body that reached us changed must not be
        // able to hand the downloader somebody else's executable.
        for url in [
            "https://example.invalid/DivinePulse_0.3.0_x64-setup.exe",
            "http://github.com/ParasWadkar/DivinePulse/releases/download/v0.3.0/setup.exe",
            "https://github.com.evil.invalid/ParasWadkar/DivinePulse/releases/setup.exe",
            "https://github.com/SomebodyElse/Divine-IDM/releases/download/v0.3.0/setup.exe",
        ] {
            let body = serde_json::json!({
                "tag_name": "v0.3.0",
                "assets": [{ "browser_download_url": url }],
            });
            assert_eq!(read("0.2.1", &body), None, "{url} was offered");
        }
    }

    #[test]
    fn an_answer_of_another_shape_is_simply_nothing() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({ "tag_name": 3 }),
            serde_json::json!({ "tag_name": "v0.3.0" }),
            serde_json::json!({ "tag_name": "v0.3.0", "assets": "soon" }),
            serde_json::json!({ "message": "API rate limit exceeded" }),
        ] {
            assert_eq!(read("0.2.1", &body), None, "{body} was read as a release");
        }
    }
}
