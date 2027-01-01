//! A new video in a followed list waits for the drive it is to be saved on.
//!
//! A plain `#[test]` in a binary of its own, as in `following.rs`.

use std::time::{Duration, Instant};

use idm_engine::Engine;
use idm_engine::follows::{Follow, load, save};

#[test]
fn a_new_video_is_not_forgotten_because_the_drive_was_unplugged() {
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_stub-ytdlp"), tools.join("yt-dlp.exe")).unwrap();
    std::fs::write(tools.join("playlist.txt"), "two\none\n").unwrap();
    // No folder can be made inside a file, which is as good as a drive that
    // is not there and does not need one.
    let missing = dir.path().join("a-file");
    std::fs::write(&missing, "").unwrap();
    let settings = serde_json::json!({ "download_dir": missing.join("downloads") });
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    // SAFETY: the only test in this binary, before anything reads them.
    unsafe {
        std::env::set_var("IDM_STATE_DIR", dir.path());
        std::env::set_var("PATH", &tools);
    }

    let kept = dir.path().join("follows.json");
    let mut follow = Follow::new(7, "https://example.invalid/list".into());
    follow.seen = Some(vec!["https://example.invalid/watch?v=one".into()]);
    save(&kept, &[follow]);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _engine = Engine::new(dir.path().join("elsewhere"), 4, runtime.handle());

    let deadline = Instant::now() + Duration::from_secs(20);
    let looked = loop {
        let now = load(&kept);
        if now[0].checked > 0 || Instant::now() > deadline {
            break now;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let why = looked[0].error.as_deref().unwrap_or_default();
    assert!(why.contains("is not available"), "{looked:?}");
    assert_eq!(looked[0].seen.as_ref().unwrap().len(), 1, "still new when the drive is back");
}
