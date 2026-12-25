//! Whether a newer DivinePulse has been published.
//!
//! The app is installed from a file somebody downloaded by hand, so without
//! this nothing ever tells them a newer one exists: the window in front of
//! them is the only place that news can arrive.
//!
//! What it then does is deliberately small. It says so, and offers to fetch
//! the installer as an ordinary download -- the same engine, the same list,
//! the same resume. Running it is left to the user, because replacing a
//! program while somebody is using it is not a thing to do behind their
//! back, and because an updater that can replace the binary by itself is a
//! far larger piece of trust than a download manager needs to ask for.

use std::time::Duration;

use idm_engine::proxy::ProxyMode;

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

/// GitHub refuses a request that sends no agent. This one names the program
/// and stops there: who is running it is nobody else's business.
const AGENT: &str = "DivinePulse";

/// A published release newer than the one running.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Available {
    pub version: String,
    pub download_url: String,
}

/// Asks GitHub what the newest release is.
///
/// Every failure gives the same answer: nothing to report. No network, a
/// rate limit, a shape that has changed since this was written, a tag that
/// is not a version -- none of them is worth interrupting anybody over. A
/// download manager that nags about its own update check has the balance
/// wrong, and a check that cannot fail quietly becomes a check people turn
/// off.
pub async fn look(running: &str, proxy: &ProxyMode) -> Option<Available> {
    let client = client(proxy)?;
    let response = client
        .get(RELEASES_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    // `text` and then `serde_json`, rather than reqwest's own `json`: the
    // workspace builds reqwest without that feature, and this is not a
    // reason to turn it on for every crate that shares the binary.
    let body = response.text().await.ok()?;
    read(running, &serde_json::from_str(&body).ok()?)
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
    let url = body
        .get("assets")?
        .as_array()?
        .iter()
        .filter_map(|asset| asset.get("browser_download_url")?.as_str())
        .find(|url| url.starts_with(RELEASE_HOST) && url.to_ascii_lowercase().ends_with(".exe"))?;

    Some(Available {
        version: tag.trim().trim_start_matches(['v', 'V']).to_owned(),
        download_url: url.to_owned(),
    })
}

/// A client that goes the way the user's downloads go.
///
/// Somebody who has told the app to use a proxy has told it for a reason,
/// and a check that quietly went around it would be the one request from
/// this app that did.
fn client(proxy: &ProxyMode) -> Option<reqwest::Client> {
    let mut builder = reqwest::Client::builder().user_agent(AGENT).timeout(Duration::from_secs(20));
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
