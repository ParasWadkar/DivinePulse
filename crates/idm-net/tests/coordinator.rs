//! The coordinator driving whole downloads against the mock server.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use idm_net::download::{
    DownloadConfig, DownloadError, DownloadReport, download, download_with_progress, probe,
};
use support::MockServer;

fn byte_at(offset: u64) -> u8 {
    let mut x = (offset as u32).wrapping_add(0x9e37_79b9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85eb_ca6b);
    x = (x ^ (x >> 13)).wrapping_mul(0xc2b2_ae35);
    (x ^ (x >> 16)) as u8
}

fn assert_file_matches(path: &std::path::Path, total: u64) {
    let got = std::fs::read(path).expect("read finished file");
    assert_eq!(got.len() as u64, total, "wrong size");
    let expected: Vec<u8> = (0..total).map(byte_at).collect();
    if got != expected {
        let at = got.iter().zip(&expected).position(|(a, b)| a != b).unwrap();
        panic!("content differs at offset {at}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_downloads_a_whole_file_and_finalises_it() {
    let total = 12 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();

    let mut config = DownloadConfig::new(server.url(&format!("/honest?size={total}")), dir.path());
    // The mock server is on localhost, so there are no edges to pin to.
    config.pin_edges = false;
    config.filename = Some("payload.bin".into());

    let report = download(&config).await.expect("download should succeed");

    assert_eq!(report.total, total);
    assert_eq!(report.path, dir.path().join("payload.bin"));
    assert!(report.path.exists(), "the finished file should be at its final name");
    assert!(!dir.path().join("payload.bin.idmpart").exists(), ".part should be gone");
    assert!(!dir.path().join("payload.bin.idmjrn").exists(), "journal should be gone");
    assert_file_matches(&report.path, total);

    // Mark-of-the-Web: without it Windows treats the file as locally created.
    let mut stream = report.path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let zone = std::fs::read_to_string(stream).expect("Zone.Identifier should exist");
    assert!(zone.contains("ZoneId=3"), "expected the internet zone, got {zone}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_resumes_a_partially_downloaded_file() {
    let total = 40 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let url = server.url(&format!("/honest?size={total}"));

    // Interrupt a trickled download partway through, which is what a crash or
    // a cancelled transfer actually looks like: a .part file plus a journal
    // recording whatever the last checkpoint committed.
    //
    // Stopped once some of it is safely down, not after a fixed time. That was
    // 1.5 s, which has been too late when the engine got faster and too early
    // on a machine too busy to have saved anything yet. Four connections, so
    // what there is to resume from is in several pieces, at a speed that
    // leaves seconds of work undone.
    let mut interrupted =
        DownloadConfig::new(server.url(&format!("/slow?size={total}&bps=3000000")), dir.path());
    interrupted.pin_edges = false;
    interrupted.fixed_connections = Some(4);
    interrupted.filename = Some("payload.bin".into());
    interrupted.checkpoint_interval = Duration::from_millis(100);
    until_some_of_it_is_saved(&interrupted).await;

    let part = dir.path().join("payload.bin.idmpart");
    let journal = dir.path().join("payload.bin.idmjrn");
    assert!(part.exists(), "a partial file should remain");
    assert!(journal.exists(), "a journal should remain to resume from");

    // Now finish it from the honest route; the journal must stop it starting over.
    let mut good = DownloadConfig::new(url, dir.path());
    good.pin_edges = false;
    good.filename = Some("payload.bin".into());
    let report = download(&good).await.expect("resume should succeed");

    assert!(report.resumed_bytes > 0, "should have resumed, not restarted");
    assert_file_matches(&report.path, total);
}

/// Downloads until part of the file is safely on disk and stops there, the way
/// a pause does it: by dropping the future.
async fn until_some_of_it_is_saved(config: &DownloadConfig) {
    let got = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = Arc::clone(&got);
    let running = download_with_progress(config, move |progress| {
        seen.store(progress.durable, std::sync::atomic::Ordering::SeqCst);
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::select! {
            _ = running => panic!("it was meant to be interrupted"),
            _ = async {
                while got.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
    })
    .await
    .expect("some of it should have arrived");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_is_renamed_without_being_interrupted() {
    let total = 8 << 20;
    let server = MockServer::start();
    // In many pieces and in one, which are written by different code.
    for route in ["honest", "ignores-range"] {
        let dir = tempfile::tempdir().unwrap();
        let mut config =
            DownloadConfig::new(server.url(&format!("/{route}?size={total}")), dir.path());
        config.filename = Some("before.bin".into());
        config.pin_edges = false;
        // Slow enough to be caught in the act.
        config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::new(4 << 20)));

        let (place, to) = (Arc::clone(&config.place), dir.path().join("after.bin"));
        let mut renamed = None;
        let report = download_with_progress(&config, |progress| {
            if renamed.is_none() && progress.durable > 0 {
                assert!(progress.durable < total, "or this tested nothing");
                renamed = Some(place.rename(&to));
            }
        })
        .await
        .expect("it should carry on");

        renamed.expect("some of it should have been reported").expect("it should be allowed");
        assert_eq!(report.path, dir.path().join("after.bin"), "{route}");
        assert_eq!(report.stats.retries, 0, "{route}: nothing was fetched again");
        assert_file_matches(&report.path, total);
        assert_nothing_left_over(dir.path());
        assert!(!dir.path().join("before.bin").exists());
    }
}

/// Nothing half-finished left beside the file.
fn assert_nothing_left_over(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".idm"), "{name} was left behind");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_only_sends_whole_files_is_still_downloaded_from() {
    // Each of these was refused outright, GitHub's "Download ZIP" with them,
    // because the file could not be split. Any browser would have saved it.
    let total = 3 << 20;
    let server = MockServer::start();
    for route in ["no-accept-ranges", "ignores-range", "chunked"] {
        let dir = tempfile::tempdir().unwrap();
        let config = DownloadConfig::new(server.url(&format!("/{route}?size={total}")), dir.path());
        let mut last = 0;
        let report = download_with_progress(&config, |progress| last = progress.durable)
            .await
            .unwrap_or_else(|error| panic!("/{route}: {error}"));

        assert_eq!(report.total, total, "/{route}");
        assert_eq!(last, total, "/{route}: the last word on progress is that it is done");
        assert_eq!(report.connections_settled_at, 1, "/{route}");
        assert_file_matches(&report.path, total);
        assert_nothing_left_over(dir.path());
    }
}

#[tokio::test]
async fn an_unknown_length_is_reported_as_unknown() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let config = DownloadConfig::new(server.url("/chunked?size=65536"), dir.path());
    let mut totals = Vec::new();
    download_with_progress(&config, |progress| totals.push(progress.total)).await.unwrap();
    assert!(!totals.is_empty() && totals.iter().all(|total| *total == 0), "{totals:?}");
}

#[tokio::test]
async fn a_link_good_for_one_visit_is_visited_once() {
    // The answer to the ranged request *is* the file when the range is
    // ignored. Dropping it to ask again costs the download.
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let config = DownloadConfig::new(server.url("/good-for-one-visit?size=200000"), dir.path());
    let report = download(&config).await.expect("the first answer was the file");
    assert_eq!(report.path.file_name().unwrap(), "invoice.pdf");
    assert_file_matches(&report.path, 200_000);
}

#[tokio::test]
async fn a_whole_file_cut_short_is_begun_again_and_not_for_ever() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/whole-cut-short?size=500000&cuts=1");
    let report = download(&DownloadConfig::new(url, dir.path())).await.expect("second time lucky");
    assert_eq!(report.stats.retries, 1);
    assert_file_matches(&report.path, 500_000);

    // And one that never gets through says so, in a way that is not retried:
    // every attempt costs the whole file over again.
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/whole-cut-short?size=500000&cuts=99");
    let error = download(&DownloadConfig::new(url, dir.path())).await.unwrap_err();
    assert!(matches!(error, DownloadError::CutShort { attempts: 3 }), "{error:?}");
    assert!(!error.is_transient());
    assert!(!dir.path().join("whole-cut-short").exists(), "half a file is not the file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn being_refused_one_connection_more_is_not_being_refused_the_file() {
    // Four at a time, and "forbidden" to the fifth. The whole download was
    // called an expired link, with four connections busy sending it.
    let total = 24 << 20;
    for status in [403, 404, 400] {
        let server = MockServer::start();
        let dir = tempfile::tempdir().unwrap();
        let url = server.url(&format!("/refuses-more?size={total}&status={status}"));
        let mut config = DownloadConfig::new(url, dir.path());
        config.filename = Some("payload.bin".into());
        config.pin_edges = false;
        let report = download(&config).await.unwrap_or_else(|error| panic!("{status}: {error}"));
        assert!(report.stats.refusals > 0, "{status}: nothing was refused, so nothing was tested");
        assert_file_matches(&report.path, total);
    }
}

#[tokio::test]
async fn a_server_that_is_busy_is_worth_asking_again() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let config = DownloadConfig::new(server.url("/refuses-more?size=1000&busy=1"), dir.path());
    let error = download(&config).await.unwrap_err();
    assert!(error.is_transient());
    let asked = Some(Duration::from_secs(7));
    assert!(
        matches!(error, DownloadError::Busy { status: 503, retry_after } if retry_after == asked),
        "{error:?}"
    );
    download(&config).await.expect("and the second time it was not");
}

#[tokio::test]
async fn a_web_page_is_not_saved_as_though_it_were_the_file() {
    // With or without a length: what decides is that it is a page. A sign-in
    // form saved as `setup.exe` would look exactly like a finished download.
    let server = MockServer::start();
    for query in ["", "?length=1"] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = DownloadConfig::new(server.url(&format!("/web-page{query}")), dir.path());
        config.filename = Some("setup.exe".into());
        let error = download(&config).await.unwrap_err();
        assert!(matches!(error, DownloadError::WebPage), "{query:?}: {error:?}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    let dir = tempfile::tempdir().unwrap();
    let config = DownloadConfig::new(server.url("/web-page?length=1&save=1"), dir.path());
    let report = download(&config).await.expect("the server said to save this one");
    assert_eq!(report.path.file_name().unwrap(), "page.html");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partial_file_is_not_thrown_away_because_one_answer_ignored_the_range() {
    let total = 16 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let mut config = DownloadConfig::new(server.url(&format!("/honest?size={total}")), dir.path());
    config.filename = Some("payload.bin".into());
    config.pin_edges = false;
    config.checkpoint_interval = Duration::from_millis(20);
    config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::new(2 << 20)));

    until_some_of_it_is_saved(&config).await;

    let mut elsewhere = config.clone();
    elsewhere.url = server.url(&format!("/ignores-range?size={total}"));
    let error = download(&elsewhere).await.unwrap_err();
    assert!(matches!(error, DownloadError::NoRangeSupport), "{error:?}");

    config.fetch.limiter = None;
    let report = download(&config).await.expect("and it carries on from the right address");
    assert!(report.resumed_bytes > 0, "what was on disk should have been kept");
    assert_file_matches(&report.path, total);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_file_takes_one_request() {
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let total = 3 << 20;
    let mut config =
        DownloadConfig::new(server.url(&format!("/answers-once?size={total}")), dir.path());
    config.pin_edges = false;
    let report = download(&config).await.expect("everything was in the first answer");
    assert_eq!(report.stats.requests, 1);
    assert_file_matches(&report.path, total);
    assert_nothing_left_over(dir.path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_answer_stops_where_the_next_piece_begins() {
    // It was asked for before the file was divided, so it can hold more than
    // the first piece, less than it, or exactly the file.
    let server = MockServer::start();
    for (total, connections) in [(9 << 20, 16), (40 << 20, 1), (4 << 20, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let mut config =
            DownloadConfig::new(server.url(&format!("/honest?size={total}")), dir.path());
        config.pin_edges = false;
        config.fixed_connections = Some(connections);
        let report = download(&config).await.expect("download should succeed");
        assert_file_matches(&report.path, total);
        assert_nothing_left_over(dir.path());
    }
}

/// Downloads 12 MiB from a server that misbehaves as `query` says, and hands
/// back how it went and how long it took.
///
/// Slowly, at a megabyte a second for each connection, so that what a fault
/// costs is many seconds and the work itself is next to none. At four times
/// the speed the limits below were a few seconds from the truth, and a busy
/// build machine crossed them with nothing wrong.
async fn from_a_troubled_server(
    query: &str,
    connections: Option<u32>,
) -> (DownloadReport, Duration) {
    let total = 12 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let url = server.url(&format!("/one-in-four?size={total}&bps=1000000&{query}"));
    let mut config = DownloadConfig::new(url, dir.path());
    config.filename = Some("payload.bin".into());
    config.pin_edges = false;
    config.fixed_connections = connections;
    let began = std::time::Instant::now();
    let report = tokio::time::timeout(Duration::from_secs(60), download(&config))
        .await
        .unwrap_or_else(|_| panic!("{query}: never finished"))
        .unwrap_or_else(|error| panic!("{query}: {error}"));
    let took = began.elapsed();
    assert_file_matches(&report.path, total);
    assert_nothing_left_over(dir.path());
    (report, took)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_that_goes_silent_is_given_up_on() {
    // There was no limit at all, and the download waited for ever.
    let (report, took) = from_a_troubled_server("trouble=silent", None).await;
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert!(report.stats.silent + report.stats.hedges + report.stats.steals > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_is_never_answered_is_given_up_on() {
    let (_, took) = from_a_troubled_server("trouble=mute", None).await;
    assert!(took < Duration::from_secs(40), "{took:?}");
}

/// Whether a download gets past a dead address in this long, in one of three
/// goes.
///
/// GitHub's machine stands still for seconds at a time now and then, and by the
/// clock that is a dead address being waited for. It does not do so three times
/// running, and waiting for one does. A new address each time, because one
/// that did not answer is remembered.
async fn gets_past_a_dead_address(host: u8, at: usize, within: Duration) {
    let mut took = Vec::new();
    for go in 0..3 {
        took.push(with_a_dead_address(&format!("192.0.2.{}", host + go), at).await);
        if took.last().unwrap() < &within {
            return;
        }
    }
    panic!("{took:?}");
}

/// One of the server's addresses is `dead`, and it comes `at` that place.
async fn with_a_dead_address(dead: &str, at: usize) -> Duration {
    let total = 12 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    // By name, because an address in its place is not looked up at all.
    let url = server.url(&format!("/one-in-four?size={total}&bps=1000000"));
    let port = url.rsplit(':').next().unwrap().split('/').next().unwrap().parse().unwrap();
    let mut addresses = vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))];
    addresses.insert(at, std::net::SocketAddr::new(dead.parse().unwrap(), port));

    let mut config = DownloadConfig::new(url.replace("127.0.0.1", "files.test"), dir.path());
    config.filename = Some("payload.bin".into());
    config.fixed_connections = Some(4);
    config.http.proxy = idm_net::client::ProxyMode::Direct;
    config.http.addresses = Some(addresses.into());
    let began = std::time::Instant::now();
    let report = tokio::time::timeout(Duration::from_secs(60), download(&config))
        .await
        .expect("never finished")
        .expect("one address works");
    let took = began.elapsed();
    assert_file_matches(&report.path, total);
    assert_nothing_left_over(dir.path());
    took
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_that_cannot_be_reached_is_left_alone() {
    // Three seconds with four connections, and half of them went to an address
    // that never answered: one of the four GitHub sends files from did just
    // that. Each was waited on for ten seconds and then sent there again.
    gets_past_a_dead_address(10, 1, Duration::from_secs(8)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_does_not_wait_for_a_dead_first_address() {
    // Seven and a half seconds went by before the other was tried.
    gets_past_a_dead_address(20, 0, Duration::from_secs(7)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_does_not_wait_for_a_dead_first_address() {
    // Seven and a half seconds for the list, and as long again for each of the
    // connections its pieces were asked for over.
    let mut took = Vec::new();
    for go in 0..3 {
        let server = MockServer::start();
        let dir = tempfile::tempdir().unwrap();
        let url = server.url("/hls/master.m3u8?segments=12&size=32768");
        let port = url.rsplit(':').next().unwrap().split('/').next().unwrap().parse().unwrap();
        let mut options = idm_net::stream::StreamOptions::new(dir.path());
        options.http.proxy = idm_net::client::ProxyMode::Direct;
        options.http.addresses = Some(
            [[192, 0, 2, 30 + go], [127, 0, 0, 1]]
                .map(|address| std::net::SocketAddr::from((address, port)))
                .into(),
        );
        let began = std::time::Instant::now();
        let url = url.replace("127.0.0.1", "films.test");
        let report = idm_net::stream::download(&url, &options, |_| {}).await.unwrap();
        took.push(began.elapsed());
        assert_file_matches(&report.path, 12 * 32768);
        if took.last().unwrap() < &Duration::from_secs(3) {
            return;
        }
    }
    panic!("{took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rescue_does_not_go_down_the_connection_that_died() {
    // Over HTTP/2 everything a lane does shares one connection, and what was
    // sent to rescue the end of the file took its turn on the dead one.
    let total = 12 << 20;
    let server = MockServer::start_h2();
    let dir = tempfile::tempdir().unwrap();
    let url = server.url(&format!("/one-in-four?size={total}&bps=1000000&trouble=connection"));
    let mut config = DownloadConfig::new(url, dir.path());
    config.filename = Some("payload.bin".into());
    config.pin_edges = false;
    config.fixed_connections = Some(4);
    config.http.http2_unasked = true;
    let began = std::time::Instant::now();
    let report = tokio::time::timeout(Duration::from_secs(60), download(&config))
        .await
        .expect("never finished")
        .expect("the other connection works");
    let took = began.elapsed();
    assert_eq!(report.http_version, "HTTP/2.0");
    assert_file_matches(&report.path, total);
    assert_nothing_left_over(dir.path());
    assert!(took < Duration::from_secs(11), "{took:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_connections_do_not_hold_up_the_end() {
    // Left to themselves the slow ones have 768 KiB each to do at 50 KB/s,
    // which is over fifteen seconds; the rest are done in one.
    // Sixteen, because a machine too busy to gain by them settles on fewer,
    // and with every one of those a slow one there is nobody left to help.
    let (report, took) = from_a_troubled_server("trouble=slow", Some(16)).await;
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(report.stats.steals + report.stats.hedges > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_connections_a_server_allows_are_all_kept() {
    // Every refusal used to halve the number at work, so a server that
    // allows four was left with one. Alone, one needs twelve seconds at this
    // speed; four need three.
    let (report, took) = from_a_troubled_server("most=4", None).await;
    assert!(took < Duration::from_secs(9), "{took:?}");
    assert!(report.stats.refusals > 0, "or this tested nothing");
    // Usually eight to sixteen, and now and then forty when the answers come
    // in an unlucky order. An engine that never learns the number asks more
    // than three thousand times.
    assert!(report.stats.refusals < 200, "and it does not keep asking: {:?}", report.stats);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_speed_limit_is_not_mistaken_for_silence() {
    // Sixteen connections taking turns at 128 KB/s each wait longer between
    // reads than a silent server is allowed to.
    let total = 1 << 20;
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let mut config = DownloadConfig::new(server.url(&format!("/honest?size={total}")), dir.path());
    config.filename = Some("payload.bin".into());
    config.pin_edges = false;
    config.fixed_connections = Some(16);
    config.fetch.limiter = Some(Arc::new(idm_net::limiter::RateLimiter::new(128 << 10)));
    let began = std::time::Instant::now();
    let report = download(&config).await.expect("slowly, but surely");
    assert!(began.elapsed() > Duration::from_secs(4), "or this tested nothing");
    assert_eq!(report.stats.silent, 0);
    assert_file_matches(&report.path, total);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_probe_learns_the_filename_and_validator() {
    let total = 2 << 20;
    let server = MockServer::start();
    let config = DownloadConfig::new(server.url(&format!("/honest?size={total}")), ".");
    let target = probe(&config).await.expect("probe should succeed");

    assert_eq!(target.total, total);
    assert_eq!(target.validator, idm_core::journal::ValidatorKind::StrongETag);
    assert!(target.etag.is_some());
    assert_eq!(target.filename, "honest", "derived from the URL path");
}
