//! The engine's own tasks, in an engine built the way the app builds one.
//!
//! The schedule, the stall watchdog and the progress writer all had tests,
//! and all of them passed, and none of the three had ever run in the app.
//! Those tests are `#[tokio::test]`, so a runtime was always current when the
//! engine was built; the app builds its engine in `main`, where none is. So
//! this file is a plain `#[test]`, and that is the point of it.

use std::time::{Duration, Instant};

use idm_engine::Engine;
use idm_ipc::{ClientInfo, DownloadRequest, Handler, JobState, Request, Response};

#[test]
fn the_schedule_runs_in_an_engine_built_outside_a_runtime() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary, before anything reads it.
    unsafe { std::env::set_var("IDM_STATE_DIR", dir.path()) };

    // A window with no downloading in it, all day every day, left by a
    // previous run: the rule is in the database before the engine is built,
    // so only the background task can put it into force.
    idm_engine::open_store_or_reason()
        .unwrap()
        .upsert_bandwidth_rule(None, 0b111_1111, 0, 24 * 60, 0, true)
        .unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert!(tokio::runtime::Handle::try_current().is_err(), "or this tests nothing");
    let engine = Engine::new(dir.path().join("downloads"), 4, runtime.handle());

    let desktop = ClientInfo { name: "desktop".to_owned(), client_id: None };
    // Nothing listens there, so one that is started fails within moments and
    // one that is held back stays queued.
    let mut held = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    for attempt in 0.. {
        if held || Instant::now() > deadline {
            break;
        }
        let state = runtime.block_on(async {
            let request = DownloadRequest {
                url: format!("http://127.0.0.1:9/{attempt}.bin"),
                ..Default::default()
            };
            let reply = engine.handle(&desktop, Request::Enqueue(request)).await;
            let Response::Accepted { id } = reply else { panic!("{reply:?}") };
            tokio::time::sleep(Duration::from_millis(300)).await;
            let reply = engine.handle(&desktop, Request::Status { id: Some(id) }).await;
            let Response::Status { jobs } = reply else { panic!("{reply:?}") };
            // Out of the way, or a few of these would fill every slot and
            // the next would be queued for want of one -- which looks the
            // same from here, and passed this test with the fix taken out.
            engine.handle(&desktop, Request::Cancel { id }).await;
            jobs[0].state
        });
        // The first may beat the schedule's first look, which is a race the
        // app does not lose: it adds nothing in its first milliseconds.
        held = state == JobState::Queued;
    }
    assert!(held, "a stop window was in force and downloads started anyway");
}
