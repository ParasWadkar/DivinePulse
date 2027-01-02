//! Fetches one torrent the way the app does and says how it went, a line of
//! JSON every quarter of a second. What `tests/bench/swarm.mjs` races.
//!
//! ```text
//! cargo run --release -p idm-torrent --example fetch -- <torrent|magnet> <folder> [seconds] [bytes a second to send]
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use idm_torrent::{Connectivity, Phase, Source, Torrents};

/// No limit of any kind.
struct Free;

impl idm_torrent::Gate for Free {
    fn pass(
        &self,
        _: std::num::NonZeroU32,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [what, into, rest @ ..] = args.as_slice() else {
        eprintln!("fetch <torrent|magnet> <folder> [seconds]");
        std::process::exit(2);
    };
    let seconds = rest.first().and_then(|s| s.parse().ok()).unwrap_or(600);
    let upload = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let into = std::path::PathBuf::from(into);
    let source = Source::parse(what).expect("not a torrent");
    let how = Connectivity { port: 0, utp: true, forward_port: false, ..Default::default() };

    let began = Instant::now();
    let torrents = Torrents::start(&into.join("state"), into.clone(), &how, Arc::new(Free))
        .await
        .expect("the engine would not start");
    torrents.set_upload_limit(upload);
    let listing = torrents.inspect(&source).await.expect("could not be read");
    let torrent = torrents
        .start_listed(&listing, &into, None, Arc::new(Free))
        .await
        .expect("would not start");
    loop {
        let now = torrent.progress();
        let fetched: u64 = torrent.peers().iter().map(|peer| peer.fetched).sum();
        let web: u64 = torrent
            .peers()
            .iter()
            .filter(|peer| peer.transport.as_deref().is_some_and(|how| how.starts_with("http")))
            .map(|peer| peer.fetched)
            .sum();
        println!(
            r#"{{"t":{:.2},"have":{},"part":{},"total":{},"fetched":{fetched},"web":{web},"peers":{},"known":{},"up":{}}}"#,
            began.elapsed().as_secs_f64(),
            now.downloaded,
            torrent.unchecked(),
            now.total.unwrap_or(0),
            now.peers,
            now.known,
            now.uploaded,
        );
        if let Phase::Failed(why) = &now.phase {
            eprintln!("failed: {why}");
            std::process::exit(1);
        }
        if now.phase == Phase::Finished || began.elapsed() > Duration::from_secs(seconds) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    std::process::exit(0);
}
