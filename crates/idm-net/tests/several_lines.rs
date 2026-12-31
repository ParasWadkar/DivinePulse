//! One download over two lines to the internet.
//!
//! Loopback has a great many addresses, so `127.0.0.2` stands in for a second
//! network card: a connection made from it is seen by the server as coming
//! from somebody else, which is the whole of what a second line is.

mod support;

use std::net::IpAddr;

use idm_net::download::{DownloadConfig, download, small_file};
use support::MockServer;

const SIZE: u64 = 40 << 20;
const OTHER: &str = "127.0.0.2";

/// As in tests/mock-server/server.mjs, and sharing no code with it.
fn byte_at(offset: u64) -> u8 {
    let mut x = (offset as u32).wrapping_add(0x9e37_79b9);
    x = (x ^ (x >> 16)).wrapping_mul(0x85eb_ca6b);
    x = (x ^ (x >> 13)).wrapping_mul(0xc2b2_ae35);
    (x ^ (x >> 16)) as u8
}

struct Outcome {
    lines_used: usize,
    /// How much the server sent to the other address, and in all.
    other: u64,
    all: u64,
}

async fn fetch(how: &str, lines: &[&str]) -> Outcome {
    let server = MockServer::start();
    let dir = tempfile::tempdir().unwrap();
    let mut config =
        DownloadConfig::new(server.url(&format!("/lines?size={SIZE}{how}")), dir.path());
    config.filename = Some("payload.bin".into());
    config.lines = lines.iter().map(|line| line.parse::<IpAddr>().unwrap()).collect();
    let report = download(&config).await.expect("the download should finish");

    let written = std::fs::read(&report.path).unwrap();
    assert_eq!(written.len() as u64, SIZE);
    let wrong = written.iter().enumerate().position(|(at, byte)| *byte != byte_at(at as u64));
    assert_eq!(wrong, None, "the file differs from what was sent");

    let who = DownloadConfig::new(server.url("/lines?who"), dir.path());
    let who = String::from_utf8(small_file(&who, 4096).await.unwrap()).unwrap();
    let sent = |address: &str| {
        who.split(',')
            .find(|part| part.contains(&format!("\"{address}\"")))
            .and_then(|part| part.rsplit(':').next())
            .map_or(0, |count| count.trim_matches('}').parse::<u64>().unwrap())
    };
    let other = sent(OTHER);
    Outcome { lines_used: report.lines_used, other, all: other + sent("127.0.0.1") }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_comes_over_both_lines() {
    let outcome = fetch("", &[OTHER]).await;
    assert_eq!(outcome.lines_used, 1);
    assert!(outcome.other > SIZE / 5, "only {} came over the other line", outcome.other);
    assert!(outcome.all < SIZE + SIZE / 4, "{} was sent for {SIZE}", outcome.all);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_made_for_one_address_is_fetched_from_it_alone() {
    let outcome = fetch("&only=127.0.0.1", &[OTHER]).await;
    assert_eq!((outcome.lines_used, outcome.other), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_that_is_refused_later_on_is_left_out_and_nothing_is_lost() {
    // Answers the first question and none after it.
    fetch("&only=127.0.0.1&later", &[OTHER]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_line_that_is_not_there_any_more_changes_nothing() {
    // No card has this address, so nothing can be sent from it.
    let outcome = fetch("", &["192.0.2.77"]).await;
    assert_eq!((outcome.lines_used, outcome.other), (0, 0));
}
