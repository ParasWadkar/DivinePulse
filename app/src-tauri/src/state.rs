//! What the window is allowed to ask the engine, and how.

use std::sync::Arc;

use idm_ipc::server::Handler;
use idm_ipc::{ClientInfo, DownloadRequest, Request, Response};

/// What the add dialog's Advanced section can supply for one download.
///
/// A struct rather than four more arguments, because two of them are
/// secrets and keeping them named together is what lets the `Debug` below
/// be written once instead of being remembered at every call.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub struct Advanced {
    pub referrer: Option<String>,
    pub cookies: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Written out, so the cookies and the password cannot reach a log.
impl std::fmt::Debug for Advanced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn held(value: &Option<String>) -> &'static str {
            if value.is_some() { "<set>" } else { "<unset>" }
        }
        f.debug_struct("Advanced")
            .field("referrer", &self.referrer)
            .field("cookies", &held(&self.cookies))
            .field("username", &held(&self.username))
            .field("password", &held(&self.password))
            .finish()
    }
}

pub struct AppState {
    pub engine: Arc<idm_engine::Engine>,
    /// Read-only companion handle for the history view.
    ///
    /// The engine owns its own handle and writes through it; this one only
    /// reads finished rows. Two handles on one SQLite file are what WAL is
    /// for, and the alternative — widening the IPC protocol with a history
    /// request — would put a query on the wire that only this process can
    /// usefully answer.
    store: Option<Arc<idm_store::Store>>,
    /// Why there is no store, when there is none.
    ///
    /// Carried into every snapshot so the window can say "History is
    /// unavailable: …" instead of the far worse lie "Nothing has been
    /// downloaded yet". Under `windows_subsystem = "windows"` this is the
    /// only place the failure can surface at all.
    store_error: Option<String>,
    /// Identifies the window to the engine.
    ///
    /// Not a browser client, so the engine allows it to manage pairings and
    /// change settings; the browser kill switch does not apply to it, which
    /// is the whole point of a switch the app can still reach.
    client: ClientInfo,
    /// A published release newer than this one, once a check has found one.
    ///
    /// Kept here rather than announced, for the same reason as `opened`: the
    /// first check can finish before anybody has the History pane open or
    /// the window in front of them, and a notice sent into nothing is lost.
    /// It rides out on every snapshot instead, like `store_error`.
    update: std::sync::Mutex<Option<crate::update::Update>>,
    /// Held while an installer is being fetched, so that the daily look and
    /// somebody pressing the button do not write one file between them.
    pub fetching_update: tokio::sync::Mutex<()>,
    /// The address last copied, while it is being offered.
    copied: std::sync::Mutex<Option<String>>,
    /// Files the shell opened with this app, waiting for the window to ask.
    ///
    /// Kept rather than only announced, because a double-click can launch the
    /// app from cold: the file is known before there is a window to tell, and
    /// an event sent into nothing is lost. The window collects these when it
    /// loads, and again whenever it is told there are more.
    opened: std::sync::Mutex<Vec<String>>,
}

impl AppState {
    pub fn new() -> Self {
        let output_dir = default_download_dir();
        let (store, store_error) = match idm_engine::open_store_or_reason() {
            Ok(store) => (Some(store), None),
            Err(reason) => (None, Some(reason)),
        };
        Self {
            // Named rather than found: this runs in `main`, before any runtime
            // is the current one. See `Engine::new`.
            engine: idm_engine::Engine::new(output_dir, 16, tauri::async_runtime::handle().inner()),
            store,
            store_error,
            client: ClientInfo { name: "desktop".to_owned(), client_id: None },
            update: std::sync::Mutex::new(None),
            fetching_update: tokio::sync::Mutex::new(()),
            copied: std::sync::Mutex::new(None),
            opened: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Records a newer release, and how far along it is, for the window.
    pub fn note_update(&self, found: &crate::update::Available, stage: crate::update::Stage) {
        if let Ok(mut update) = self.update.lock() {
            *update = Some(crate::update::Update { available: found.clone(), stage });
        }
    }

    /// The newer release last heard of, if there is one.
    pub fn update(&self) -> Option<crate::update::Update> {
        self.update.lock().ok().and_then(|found| found.clone())
    }

    /// Whether new versions should be fetched without being asked for.
    pub async fn fetches_updates(&self) -> bool {
        match self.request(Request::GetSettings).await {
            Response::Settings(settings) => settings.auto_update,
            _ => false,
        }
    }

    /// Offers an address that was copied, or takes the offer back.
    pub fn offer(&self, url: Option<String>) {
        if let Ok(mut copied) = self.copied.lock() {
            *copied = url;
        }
    }

    /// Records files the shell opened with this app.
    pub fn note_opened(&self, files: Vec<String>) {
        if let Ok(mut opened) = self.opened.lock() {
            opened.extend(files);
        }
    }

    /// Hands over, and forgets, everything recorded since the last call.
    ///
    /// Forgets so the same notice is not raised twice: it is a statement
    /// about something that just happened, not a standing fact.
    pub fn take_opened(&self) -> Vec<String> {
        self.opened.lock().map(|mut opened| std::mem::take(&mut *opened)).unwrap_or_default()
    }

    pub async fn request(&self, request: Request) -> Response {
        Handler::handle(&*self.engine, &self.client, request).await
    }

    /// For requests whose only interesting outcome is whether they worked.
    pub async fn simple(&self, request: Request) -> Result<(), String> {
        match self.request(request).await {
            Response::Rejected { reason } => Err(reason),
            Response::Error { message } => Err(message),
            _ => Ok(()),
        }
    }

    pub async fn add_download(
        &self,
        url: String,
        filename: Option<String>,
        mirrors: Vec<String>,
        queue: Option<i64>,
        advanced: Advanced,
        again: bool,
    ) -> Result<u64, String> {
        let request = DownloadRequest {
            url,
            again,
            filename,
            mirrors,
            queue,
            referrer: advanced.referrer,
            cookies: advanced.cookies,
            username: advanced.username,
            password: advanced.password,
            ..Default::default()
        };
        match self.request(Request::Enqueue(request)).await {
            Response::Accepted { id } => Ok(id.0),
            Response::Rejected { reason } => Err(reason),
            Response::Error { message } => Err(message),
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    /// The way out the engine is currently configured to take.
    ///
    /// Read through the engine rather than kept here, so the window cannot
    /// drift from what downloads are actually doing. A failure to read falls
    /// back to the default, which honours the machine's own configuration.
    /// Takes the address it is about to fetch, because a proxy script
    /// decides per address and cannot be asked without one.
    pub async fn proxy(&self, url: &str) -> idm_engine::proxy::ProxyMode {
        match self.request(Request::GetSettings).await {
            Response::Settings(settings) => idm_engine::proxy::mode_for(&settings, url).await,
            _ => idm_engine::proxy::ProxyMode::default(),
        }
    }

    /// Only the downloads, in the shape a snapshot carries them.
    pub async fn jobs(&self) -> Result<Vec<serde_json::Value>, String> {
        match self.request(Request::Status { id: None }).await {
            Response::Status { jobs } => jobs
                .into_iter()
                .map(|job| serde_json::to_value(job).map_err(|error| error.to_string()))
                .collect(),
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    /// The same list for this side to read, rather than to pass on.
    pub async fn job_list(&self) -> Vec<idm_ipc::protocol::JobStatus> {
        match self.request(Request::Status { id: None }).await {
            Response::Status { jobs } => jobs,
            _ => Vec::new(),
        }
    }

    /// Jobs and settings together, from one instant.
    pub async fn snapshot(&self) -> Result<serde_json::Value, String> {
        let jobs = match self.request(Request::Status { id: None }).await {
            Response::Status { jobs } => jobs,
            Response::Error { message } => return Err(message),
            _ => Vec::new(),
        };
        let settings = match self.request(Request::GetSettings).await {
            Response::Settings(settings) => Some(settings),
            _ => None,
        };
        let (paired, pending) = match self.request(Request::ListPairings).await {
            Response::Pairings { paired, pending } => (paired, pending),
            _ => (Vec::new(), Vec::new()),
        };
        // Here rather than only when the Queues panel is opened, because the
        // numbers on it are what it is for: how many of a queue's downloads
        // are going and how many are held back. Asked for once per tick
        // alongside everything else, so the engine stays the only thing
        // counting them -- it counts a job that has been handed a slot as
        // running, which the window cannot tell from its own job list.
        // Refused when there is no database, which is not an error here.
        let queues = match self.request(Request::ListQueues).await {
            Response::Queues { queues } => queues,
            _ => Vec::new(),
        };

        // Asked for every tick like the rest. A countdown to the machine
        // shutting down is the one thing here the window must never be
        // stale about: it is the only place the person can stop it.
        let armed = match self.request(Request::ArmedAction).await {
            Response::Armed { armed } => armed,
            _ => None,
        };

        // Asked for with the rest rather than once when Settings opens:
        // the session starts on the first torrent and can be put away
        // again when idle, so a value fetched once would be wrong for most
        // of the time somebody is looking at it.
        let (torrent_port, torrent_reached) = match self.request(Request::TorrentPort).await {
            Response::TorrentPort { port, reached } => (port, reached),
            _ => (None, false),
        };

        let allowance = match self.request(Request::DataAllowance).await {
            Response::DataAllowance { allowance } => allowance,
            _ => None,
        };

        let top = self.engine.top_speed().await;

        Ok(serde_json::json!({
            "jobs": jobs,
            "top_speed": { "run": top.run, "bytes_per_sec": top.bytes_per_sec },
            "allowance": allowance,
            "copied": self.copied.lock().ok().and_then(|copied| copied.clone()),
            "torrent_port": torrent_port,
            "torrent_reached": torrent_reached,
            "settings": settings,
            "paired": paired,
            "pending": pending,
            "queues": queues,
            "armed": armed,
            "store_error": self.store_error,
            "update_available": self.update(),
        }))
    }

    pub fn history(&self, limit: u32) -> Result<serde_json::Value, String> {
        let Some(store) = &self.store else {
            return Ok(serde_json::json!([]));
        };
        let rows = store.history(limit.min(500)).map_err(|error| error.to_string())?;
        Ok(serde_json::Value::Array(
            rows.into_iter()
                .map(|job| {
                    serde_json::json!({
                        "id": job.id,
                        "url": job.url,
                        "filename": job.filename,
                        "output_dir": job.output_dir,
                        "state": job.state.as_str(),
                        "downloaded": job.downloaded,
                        "total": job.total,
                        // Three fields, not one, because the list, the icon
                        // and the Technical details pane each want a
                        // different one of them. See `idm_engine::failure`.
                        "error": job.error,
                        "error_kind": job.error_kind,
                        "error_summary": job.error_summary,
                        // The page the link was followed from, which is one
                        // of the two places a published hash is looked for.
                        "referrer": job.referrer,
                        "finished_at_ms": job.finished_at_ms,
                        // When to file it under. A download that was stopped
                        // and left never finished, so it has no finish time
                        // and would otherwise group under no date at all.
                        "at_ms": job.finished_at_ms.unwrap_or(job.updated_at_ms),
                        // Whether the engine may still be holding it, which
                        // decides whether History offers to act on it or
                        // points at the Downloads tab.
                        "live": !job.state.is_finished(),
                    })
                })
                .collect(),
        ))
    }

    /// The store, or the reason there is none. A write that quietly "works"
    /// against a missing database is a lie the next restart exposes.
    fn store_or_reason(&self) -> Result<&Arc<idm_store::Store>, String> {
        self.store.as_ref().ok_or_else(|| {
            format!(
                "the history database is unavailable ({})",
                self.store_error.as_deref().unwrap_or("it could not be opened")
            )
        })
    }

    pub fn clear_history(&self) -> Result<(), String> {
        let store = self.store_or_reason()?;
        store.clear_history().map(|_| ()).map_err(|error| error.to_string())
    }

    /// Forgets the cancelled and failed rows, leaving finished downloads in
    /// the list.
    pub fn clear_incomplete_history(&self) -> Result<(), String> {
        let store = self.store_or_reason()?;
        store.clear_incomplete_history().map(|_| ()).map_err(|error| error.to_string())
    }

    /// Forgets one history row. Refused for a job the engine still has live,
    /// so a running download cannot be made to vanish from the Downloads tab
    /// by a stale History-tab click.
    pub fn remove_history_row(&self, row_id: i64) -> Result<(), String> {
        let store = self.store_or_reason()?;
        match store.job(row_id).map_err(|error| error.to_string())? {
            Some(job) if job.state.is_finished() => {}
            Some(_) => return Err("that download is still going".into()),
            None => return Ok(()),
        }
        store.remove_job(row_id).map(|_| ()).map_err(|error| error.to_string())
    }
}

/// `%USERPROFILE%\Downloads`, which is where a download manager should put
/// things unless told otherwise.
fn default_download_dir() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|home| home.join("Downloads"))
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn history_writes_fail_honestly_without_a_store() {
        let dir = tempfile::tempdir().unwrap();
        // Point the engine's own state at a throwaway, not the real machine.
        // SAFETY: this test binary's only other tests touch the registry and
        // string parsing, never the state dir, so no reader races this write.
        unsafe { std::env::set_var("IDM_STATE_DIR", dir.path()) };
        let state = AppState {
            engine: idm_engine::Engine::new(
                dir.path().to_path_buf(),
                1,
                &tokio::runtime::Handle::current(),
            ),
            store: None,
            store_error: Some("a database from the future".into()),
            client: ClientInfo { name: "test".to_owned(), client_id: None },
            update: std::sync::Mutex::new(None),
            fetching_update: tokio::sync::Mutex::new(()),
            copied: std::sync::Mutex::new(None),
            opened: std::sync::Mutex::new(Vec::new()),
        };

        for result in
            [state.clear_history(), state.clear_incomplete_history(), state.remove_history_row(1)]
        {
            let reason = result.expect_err("a write with no database must not claim success");
            assert!(reason.contains("a database from the future"), "{reason}");
        }

        // The read stays a quiet empty list -- the snapshot's `store_error`
        // is what explains it -- and that field must actually carry the
        // reason.
        let snapshot = state.snapshot().await.unwrap();
        assert_eq!(
            snapshot["store_error"].as_str(),
            Some("a database from the future"),
            "the window cannot explain what it is never told"
        );
    }
}
