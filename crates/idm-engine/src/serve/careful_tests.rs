//! What happens when somebody presses twice, changes their mind, or comes
//! back to a download after the world has moved on.
//!
//! Every one of these was a fault found by reading the code with a person in
//! mind who does not do things in order. They run whole downloads against a
//! small server, since most of them are about two parts of the engine that
//! were each right by themselves.

use std::io::Write as _;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// What the server says to one request.
#[derive(Clone, Default)]
struct Reply {
    kind: &'static str,
    body: Vec<u8>,
    /// Before anything is said.
    wait: Duration,
    /// Between one piece of the body and the next.
    drip: Duration,
}

impl Reply {
    fn file(kind: &'static str, len: usize) -> Self {
        Self { kind, body: vec![7; len], ..Self::default() }
    }
}

/// A server that does ranges, and says whatever `answer` tells it to about a
/// path. With it, how many requests it has had.
async fn server(
    answer: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> (String, Arc<AtomicU64>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (answer, asked) = (Arc::new(answer), Arc::new(AtomicU64::new(0)));
    let count = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Ok((mut call, _)) = listener.accept().await {
            let (answer, count) = (Arc::clone(&answer), Arc::clone(&count));
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = call.read_u8().await else { return };
                    head.push(byte);
                }
                count.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
                let reply = answer(&path);
                tokio::time::sleep(reply.wait).await;
                let total = reply.body.len();
                let range = head.split("range: bytes=").nth(1).and_then(|rest| {
                    let (from, to) = rest.lines().next()?.split_once('-')?;
                    Some((from.parse().ok()?, to.trim().parse().unwrap_or(total - 1)))
                });
                let (from, to): (usize, usize) = range.unwrap_or((0, total - 1));
                let to = to.min(total - 1);
                let status = if range.is_some() {
                    format!("206 Partial Content\r\nContent-Range: bytes {from}-{to}/{total}")
                } else {
                    "200 OK".to_owned()
                };
                let _ = call
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
                             ETag: \"{total}\"\r\nAccept-Ranges: bytes\r\n\
                             Connection: close\r\n\r\n",
                            reply.kind,
                            to + 1 - from
                        )
                        .as_bytes(),
                    )
                    .await;
                for piece in reply.body[from..=to].chunks(16 << 10) {
                    if call.write_all(piece).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(reply.drip).await;
                }
            });
        }
    });
    (base, asked)
}

struct Bench {
    dir: tempfile::TempDir,
    store: Arc<idm_store::Store>,
    engine: Arc<Engine>,
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(idm_store::Store::open(&dir.path().join("state.sqlite3")).unwrap());
        let engine = Engine::with_parts(
            dir.path().join("downloads"),
            4,
            dir.path().join("settings.json"),
            Some(Arc::clone(&store)),
        );
        std::fs::create_dir_all(dir.path().join("downloads")).unwrap();
        // One folder to look in.
        engine.inner.settings.try_lock().unwrap().sort_into_folders = false;
        Self { dir, store, engine }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join("downloads").join(name)
    }

    async fn settings(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.engine.settings().await;
        change(&mut settings);
        assert!(matches!(self.engine.set_settings(settings).await, Response::Settings(_)));
    }

    async fn ask(&self, url: &str) -> JobId {
        let client = ClientInfo { name: "desktop".into(), client_id: None };
        let request = DownloadRequest { url: url.into(), ..Default::default() };
        match self.engine.enqueue(&client, request).await {
            Response::Accepted { id } => id,
            other => panic!("{other:?}"),
        }
    }

    fn stored(&self, url: &str, name: &str, by_browser: bool) -> i64 {
        self.store
            .add_job(&idm_store::NewJob {
                url: url.into(),
                filename: name.into(),
                output_dir: self.dir.path().join("downloads").display().to_string(),
                needs_browser_auth: by_browser,
                ..Default::default()
            })
            .unwrap()
    }

    async fn look(&self, id: JobId) -> JobStatus {
        self.engine.inner.jobs.lock().await[&id].status.clone()
    }

    /// Waits for a download to be as described, and says how it stands.
    async fn until(&self, id: JobId, wanted: impl Fn(&JobStatus) -> bool) -> JobStatus {
        let late = Instant::now() + Duration::from_secs(30);
        loop {
            let job = self.look(id).await;
            if wanted(&job) {
                return job;
            }
            assert!(Instant::now() < late, "it never came to that: {job:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn ended(&self, id: JobId) -> JobStatus {
        self.until(id, |job| matches!(job.state, JobState::Completed | JobState::Failed)).await
    }
}

fn accepted(response: Response) -> JobId {
    match response {
        Response::Accepted { id } => id,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn one_picked_up_from_history_does_not_go_over_a_file_saved_since() {
    let (base, _) = server(|_| Reply::file("application/zip", 90_000)).await;
    let bench = Bench::new();
    let row = bench.stored(&format!("{base}/tool.zip"), "tool.zip", false);
    bench.store.set_job_state(row, idm_store::JobState::Failed, None).unwrap();
    std::fs::write(bench.at("tool.zip"), b"saved by somebody else").unwrap();

    let id = accepted(bench.engine.resume_history(row, None).await);
    let job = bench.ended(id).await;
    assert_eq!(job.state, JobState::Completed, "{:?}", job.error);
    assert_eq!(job.filename, "tool (1).zip");
    assert_eq!(std::fs::read(bench.at("tool.zip")).unwrap(), b"saved by somebody else");
    assert_eq!(std::fs::metadata(bench.at("tool (1).zip")).unwrap().len(), 90_000);
    assert_eq!(bench.store.job(row).unwrap().unwrap().filename, "tool (1).zip");
}

#[tokio::test]
async fn a_file_that_turns_up_during_the_download_is_kept_as_well() {
    let (base, _) = server(|_| Reply {
        drip: Duration::from_millis(40),
        ..Reply::file("application/zip", 400_000)
    })
    .await;
    let bench = Bench::new();
    let id = bench.ask(&format!("{base}/tool.zip")).await;
    bench.until(id, |_| bench.at("tool.zip.idmpart").exists()).await;
    std::fs::write(bench.at("tool.zip"), b"copied in by hand").unwrap();

    let job = bench.ended(id).await;
    assert_eq!((job.state, job.filename.as_str()), (JobState::Completed, "tool (1).zip"));
    assert_eq!(std::fs::read(bench.at("tool.zip")).unwrap(), b"copied in by hand");
    assert!(!bench.at("tool.zip.idmpart").exists() && !bench.at("tool.zip.idmjrn").exists());
}

#[tokio::test]
async fn asking_twice_in_one_breath_is_asking_once() {
    // The address has no name in it, so the server is asked for one first,
    // and it takes its time.
    let (base, _) = server(|_| Reply {
        wait: Duration::from_millis(150),
        ..Reply::file("application/zip", 50_000)
    })
    .await;
    let bench = Bench::new();
    let url = format!("{base}/get?id=7");
    let (one, two) = tokio::join!(bench.ask(&url), bench.ask(&url));
    assert_eq!(one, two);

    let row = bench.stored(&format!("{base}/other.zip"), "other.zip", false);
    bench.store.set_job_state(row, idm_store::JobState::Failed, None).unwrap();
    tokio::join!(bench.engine.resume_history(row, None), bench.engine.resume_history(row, None));
    let jobs = bench.engine.inner.jobs.lock().await;
    let going = jobs.values().filter(|job| job.status.url.ends_with("other.zip")).count();
    assert_eq!(going, 1, "one row, one download");
}

#[tokio::test]
async fn a_file_is_named_for_what_the_server_says_it_is() {
    let (base, _) = server(|path| match path {
        path if path.contains("app") => Reply::file("application/zip", 9_000),
        path if path.contains("php") => Reply::file("application/pdf", 9_000),
        _ => Reply::file("application/octet-stream", 9_000),
    })
    .await;
    let bench = Bench::new();
    for (path, name) in [
        ("/get/app/", "app.zip"),
        ("/download.php?id=3", "download.pdf"),
        ("/files/readme", "readme"),
        ("/", "download.bin"),
    ] {
        let id = bench.ask(&format!("{base}{path}")).await;
        let job = bench.ended(id).await;
        assert_eq!((job.state, job.filename.as_str()), (JobState::Completed, name), "{path}");
    }
}

#[tokio::test]
async fn what_a_browser_started_goes_on_without_it_where_it_can() {
    let (base, _) = server(|path| match path {
        "/open.zip" => Reply::file("application/zip", 60_000),
        // No longer signed in, and no error code to say so.
        _ => Reply::file("text/html; charset=utf-8", 4_000),
    })
    .await;
    let bench = Bench::new();
    let rows = ["open.zip", "members.zip"].map(|name| {
        let row = bench.stored(&format!("{base}/{name}"), name, true);
        bench.store.set_job_state(row, idm_store::JobState::Running, None).unwrap();
        row
    });
    bench.store.requeue_interrupted().unwrap();
    bench.settings(|settings| settings.resume_on_start = true).await;

    let ids = bench.engine.restore_interrupted().await.ids;
    assert_eq!(ids.len(), rows.len());
    let open = bench.ended(ids[0]).await;
    assert_eq!((open.state, open.note), (JobState::Completed, None));

    let members = bench.ended(ids[1]).await;
    assert_eq!(members.state, JobState::Failed);
    assert!(members.note.unwrap_or_default().contains("browser"), "and what to do about it");
    assert!(!bench.at("members.zip").exists(), "the sign-in page is not the file");
}

#[tokio::test]
async fn a_sign_in_page_does_not_wipe_out_what_is_already_here() {
    let signed_in = Arc::new(AtomicBool::new(true));
    let still = Arc::clone(&signed_in);
    let quick = Arc::new(AtomicBool::new(false));
    let hurried = Arc::clone(&quick);
    let (base, _) = server(move |_| {
        if still.load(Ordering::SeqCst) {
            let drip = Duration::from_millis(if hurried.load(Ordering::SeqCst) { 0 } else { 60 });
            Reply { drip, ..Reply::file("application/zip", 6 << 20) }
        } else {
            Reply::file("text/html", 4_000)
        }
    })
    .await;
    let bench = Bench::new();
    let id = bench.ask(&format!("{base}/big.zip")).await;
    bench.until(id, |job| job.downloaded > 200_000).await;
    assert!(matches!(bench.engine.pause(id).await, Response::Accepted { .. }));
    signed_in.store(false, Ordering::SeqCst);

    accepted(bench.engine.resume(id).await);
    let job = bench.ended(id).await;
    assert_eq!(job.state, JobState::Failed, "{job:?}");
    assert_eq!(std::fs::metadata(bench.at("big.zip.idmpart")).unwrap().len(), 6 << 20);
    assert!(bench.at("big.zip.idmjrn").exists(), "and the record of what is in it");

    // Signed in again, it goes on from there.
    signed_in.store(true, Ordering::SeqCst);
    quick.store(true, Ordering::SeqCst);
    accepted(bench.engine.resume(id).await);
    assert_eq!(bench.ended(id).await.state, JobState::Completed);
}

#[tokio::test]
async fn one_that_was_only_being_looked_over_is_not_fetched_again() {
    let (base, asked) = server(|_| Reply::file("application/zip", 70_000)).await;
    let bench = Bench::new();
    let row = bench.stored(&format!("{base}/whole.zip"), "whole.zip", false);
    bench.store.update_progress(row, 70_000, Some(70_000)).unwrap();
    bench.store.set_job_state(row, idm_store::JobState::Running, None).unwrap();
    bench.store.requeue_interrupted().unwrap();
    std::fs::write(bench.at("whole.zip"), vec![7; 70_000]).unwrap();
    bench.settings(|settings| settings.resume_on_start = true).await;

    let ids = bench.engine.restore_interrupted().await.ids;
    let job = bench.ended(ids[0]).await;
    assert_eq!((job.state, job.filename.as_str()), (JobState::Completed, "whole.zip"));
    assert_eq!(asked.load(Ordering::SeqCst), 0, "nothing had to be asked for");
}

#[tokio::test]
async fn trying_again_uses_the_proxy_as_it_is_set_now() {
    let (base, _) = server(|_| Reply::file("application/zip", 30_000)).await;
    let bench = Bench::new();
    bench
        .settings(|settings| {
            settings.proxy = idm_ipc::ProxySetting::Manual;
            settings.proxy_address = "http://127.0.0.1:9".into();
        })
        .await;
    let id = bench.ask(&format!("{base}/a.zip")).await;
    bench.until(id, |job| job.error.is_some()).await;

    bench.settings(|settings| settings.proxy = idm_ipc::ProxySetting::Direct).await;
    bench.engine.resume(id).await;
    assert_eq!(bench.ended(id).await.state, JobState::Completed);
}

#[tokio::test]
async fn one_cancelled_while_it_is_looked_over_leaves_nothing_behind() {
    let bench = Bench::new();
    let id = bench.ask("http://127.0.0.1:9/a.zip").await;
    let file = bench.at("a.zip");
    std::fs::write(&file, b"all of it").unwrap();
    // A scanner that has it open and is slow to let go.
    use std::os::windows::fs::OpenOptionsExt;
    let mut held = std::fs::OpenOptions::new().append(true).share_mode(0).open(&file).unwrap();
    held.write_all(b".").unwrap();
    {
        let mut jobs = bench.engine.inner.jobs.lock().await;
        let job = jobs.get_mut(&id).unwrap();
        if let Some(task) = job.abort.take() {
            task.abort();
        }
        job.waiting = false;
        job.status.state = JobState::Running;
        job.stage = Stage::Finishing;
        job.made = Some(file.clone());
    }
    accepted(bench.engine.cancel(id).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(held);
    let late = Instant::now() + Duration::from_secs(10);
    while file.exists() {
        assert!(Instant::now() < late, "it was left in the folder");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A download in some state, by way of the list and nothing else.
async fn in_state(bench: &Bench, url: &str, state: JobState) -> JobId {
    let id = bench.ask(url).await;
    let mut jobs = bench.engine.inner.jobs.lock().await;
    let job = jobs.get_mut(&id).unwrap();
    if let Some(task) = job.abort.take() {
        task.abort();
    }
    job.waiting = false;
    job.stage = Stage::Fetching;
    job.status.state = state;
    id
}

#[tokio::test]
async fn a_shutdown_waits_for_what_is_waiting_and_not_for_what_was_given_up() {
    let bench = Bench::new();
    bench.settings(|settings| settings.post_action = PostActionSetting::Shutdown).await;
    let inner = &bench.engine.inner;
    in_state(&bench, "http://127.0.0.1:9/done.zip", JobState::Completed).await;
    let other = in_state(&bench, "http://127.0.0.1:9/other.zip", JobState::Reconnecting).await;
    assert!(maybe_arm(inner).await.is_none(), "one is waiting for the network");

    inner.jobs.lock().await.get_mut(&other).unwrap().status.state = JobState::Failed;
    let (_, all_succeeded) = maybe_arm(inner).await.unwrap();
    assert!(!all_succeeded && inner.armed.lock().await.is_none(), "no countdown to nothing");

    inner.jobs.lock().await.get_mut(&other).unwrap().status.state = JobState::Cancelled;
    let (_, all_succeeded) = maybe_arm(inner).await.unwrap();
    assert!(all_succeeded, "one that was called off by hand has been dealt with");
}

#[tokio::test]
async fn a_shutdown_is_called_off_by_anything_that_makes_it_wrong() {
    let bench = Bench::new();
    let inner = &bench.engine.inner;
    let shutdown = |settings: &mut Settings| settings.post_action = PostActionSetting::Shutdown;
    bench.settings(shutdown).await;
    in_state(&bench, "http://127.0.0.1:9/done.zip", JobState::Completed).await;

    // Two finishing together: the window can only stop the one it knows of.
    let (first, _) = maybe_arm(inner).await.unwrap();
    let (second, _) = maybe_arm(inner).await.unwrap();
    assert!(first.is_cancelled() && !second.is_cancelled());

    bench.ask("http://127.0.0.1:9/more.zip").await;
    assert!(second.is_cancelled(), "there is more to download");

    inner.jobs.lock().await.clear();
    in_state(&bench, "http://127.0.0.1:9/done.zip", JobState::Completed).await;
    let (third, _) = maybe_arm(inner).await.unwrap();
    bench.settings(|settings| settings.speed_limit_bytes_per_sec = 5_000).await;
    assert!(!third.is_cancelled(), "that has nothing to do with it");
    bench.settings(|settings| settings.post_action = PostActionSetting::Nothing).await;
    assert!(third.is_cancelled(), "somebody changed their mind");
}

#[test]
fn a_program_is_not_mistaken_for_a_page_about_a_video() {
    assert!(names_a_program("https://x.invalid/files/setup.EXE?mirror=2"));
    assert!(!names_a_program("https://x.invalid/watch?v=setup.exe"));
    assert!(!names_a_program("https://x.invalid/clip.mp4"));
}
