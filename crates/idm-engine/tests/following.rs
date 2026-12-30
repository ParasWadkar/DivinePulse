//! A new video in a followed list becomes a download, with nobody asking.
//!
//! A plain `#[test]` in a binary of its own, for the reason
//! `background_jobs.rs` gives, and because it says where yt-dlp is by
//! changing what this process is told about the machine.

use std::time::{Duration, Instant};

use idm_engine::Engine;
use idm_engine::follows::{Follow, load, save};
use idm_ipc::{ClientInfo, Handler, Request, Response};

#[test]
fn only_the_new_video_of_a_followed_list_is_downloaded() {
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_stub-ytdlp"), tools.join("yt-dlp.exe")).unwrap();
    std::fs::write(tools.join("playlist.txt"), "two\none\n").unwrap();
    // SAFETY: the only test in this binary, before anything reads them.
    unsafe {
        std::env::set_var("IDM_STATE_DIR", dir.path());
        std::env::set_var("PATH", &tools);
    }

    // Followed in an earlier run, when only the first was there.
    let kept = dir.path().join("follows.json");
    let mut follow = Follow::new(7, "https://example.invalid/list".into());
    follow.seen = Some(vec!["https://example.invalid/watch?v=one".into()]);
    save(&kept, &[follow]);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let engine = Engine::new(dir.path().join("downloads"), 4, runtime.handle());
    let desktop = ClientInfo { name: "desktop".to_owned(), client_id: None };

    let deadline = Instant::now() + Duration::from_secs(20);
    let urls = loop {
        let reply =
            runtime.block_on(async { engine.handle(&desktop, Request::Status { id: None }).await });
        let Response::Status { jobs } = reply else { panic!("{reply:?}") };
        if !jobs.is_empty() || Instant::now() > deadline {
            break jobs.into_iter().map(|job| job.url).collect::<Vec<_>>();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(urls, ["https://example.invalid/watch?v=two"]);

    let kept = load(&kept);
    assert_eq!((kept[0].title.as_str(), kept[0].started), ("A list", 1), "{kept:?}");
    assert_eq!(kept[0].seen.as_ref().unwrap().len(), 2, "or it is new again tomorrow");
}
