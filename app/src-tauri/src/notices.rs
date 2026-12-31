//! Windows notifications: a download was taken, finished, or stopped.
//!
//! From here and not from the window. The window is told nothing while it is
//! hidden, and hidden is exactly when these are the only thing there is to
//! see: it used to send them itself, and so none ever came from the tray. A
//! download handed over by the browser then looked like one that had failed.
//!
//! Nothing is said while the window is in front, because the list is already
//! saying it. There is no setting for this in the app; Windows has one for
//! every program that sends notifications, and it is where people look.

use std::collections::HashMap;
use std::time::Duration;

use idm_ipc::JobId;
use idm_ipc::protocol::{JobState, JobStatus};
use tauri::{AppHandle, Manager};

use crate::state::AppState;

/// How often the list is looked at. A download taken from the browser should
/// be answered while the person is still looking at the page.
const LOOK_EVERY: Duration = Duration::from_millis(700);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
}

/// Tells what is new from what was already so.
#[derive(Debug, Default)]
pub struct Watcher {
    last: HashMap<JobId, JobState>,
    /// How many have finished, and stopped, since there was last nothing to do.
    finished: usize,
    stopped: usize,
}

impl Watcher {
    /// Starts with the downloads that were there before the app was. They are
    /// not news, however they are getting on.
    pub fn knowing(ids: impl IntoIterator<Item = JobId>) -> Self {
        Self { last: ids.into_iter().map(|id| (id, JobState::Paused)).collect(), ..Self::default() }
    }

    /// What has happened since the last look.
    ///
    /// `in_front` is whether the person is looking at the window. It is still
    /// noted what changed, so nothing old is announced when they look away.
    pub fn look(&mut self, jobs: &[JobStatus], in_front: bool) -> Vec<Notice> {
        let mut taken = Vec::new();
        let mut finished = Vec::new();
        let mut stopped = Vec::new();
        let mut repeats = Vec::new();

        for job in jobs {
            let was = self.last.insert(job.id, job.state);
            if was == Some(job.state) {
                continue;
            }
            match job.state {
                JobState::Completed => finished.push(job),
                JobState::Failed => stopped.push(job),
                // Nothing is being fetched, and from the tray nothing says so.
                JobState::Paused if was.is_none() && job.already.is_some() => repeats.push(job),
                JobState::Paused => {}
                // Only the first sight of it, whatever it is doing by then: a
                // server that hangs up at once has it reconnecting already.
                // Going from one to another is the engine's business.
                _ if was.is_none() => taken.push(job),
                _ => {}
            }
        }
        self.last.retain(|id, _| jobs.iter().any(|job| job.id == *id));

        self.finished += finished.len();
        self.stopped += stopped.len();
        let mut all_done = None;
        if !jobs.iter().any(|job| is_under_way(job.state)) {
            let (done, not) =
                (std::mem::take(&mut self.finished), std::mem::take(&mut self.stopped));
            // Of one download it would only say the same thing twice, and with
            // nothing new it is the last being paused or taken off the list.
            if done + not > 1 && !(finished.is_empty() && stopped.is_empty()) {
                all_done = Some(everything_done(done, not));
            }
        }

        if in_front {
            return Vec::new();
        }
        let mut notices = Vec::new();
        // In place of the last one's own. Why one stopped is still worth saying.
        if all_done.is_some() {
            finished.retain(|job| job.note.is_some());
        }
        notices.extend(about(&taken, "Downloading with DivinePulse", "downloads added", |job| {
            job.filename.clone()
        }));
        notices.extend(about(&repeats, "Already downloaded", "files you already have", |job| {
            format!("{}\nOpen DivinePulse to download it again.", job.filename)
        }));
        notices.extend(about(&finished, "Download finished", "downloads finished", |job| {
            // An archive that was not unpacked, a video in two pieces.
            match &job.note {
                Some(note) => format!("{}\n{note}", job.filename),
                None => job.filename.clone(),
            }
        }));
        notices.extend(about(&stopped, "Download stopped", "downloads stopped", |job| {
            let why = job.error.as_deref().unwrap_or("stopped unexpectedly");
            format!("{} \u{2014} {why}", job.filename)
        }));
        notices.extend(all_done);
        notices
    }
}

/// Whether it will come to something without anybody doing anything.
fn is_under_way(state: JobState) -> bool {
    matches!(state, JobState::Queued | JobState::Running | JobState::Reconnecting)
}

/// The one to wait for before switching the computer off.
fn everything_done(finished: usize, stopped: usize) -> Notice {
    let count = |n: usize| if n == 1 { "1 download".to_owned() } else { format!("{n} downloads") };
    let (title, body) = match (finished, stopped) {
        (_, 0) => ("Everything is downloaded", format!("{} finished.", count(finished))),
        (0, _) => ("Nothing left to download", format!("{} stopped.", count(stopped))),
        _ => (
            "Nothing left to download",
            format!("{} finished, {stopped} stopped before the end.", count(finished)),
        ),
    };
    Notice { title: title.to_owned(), body }
}

/// One notice, however many downloads it is about: a page of forty links
/// should not be forty of them.
fn about(
    jobs: &[&JobStatus],
    one: &str,
    several: &str,
    say: impl Fn(&JobStatus) -> String,
) -> Option<Notice> {
    match jobs {
        [] => None,
        [job] => Some(Notice { title: one.to_owned(), body: say(job) }),
        _ => {
            let mut names: Vec<&str> =
                jobs.iter().take(3).map(|job| job.filename.as_str()).collect();
            let more = format!("and {} more", jobs.len() - names.len());
            if jobs.len() > names.len() {
                names.push(&more);
            }
            Some(Notice { title: format!("{} {several}", jobs.len()), body: names.join("\n") })
        }
    }
}

/// Whether the person is looking at the window.
pub fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main").is_some_and(|window| {
        window.is_visible().unwrap_or(false)
            && !window.is_minimized().unwrap_or(false)
            && window.is_focused().unwrap_or(false)
    })
}

/// Watches the list for as long as the app runs.
pub async fn watch(app: AppHandle, mut watcher: Watcher) {
    loop {
        let jobs = app.state::<AppState>().job_list().await;
        for notice in watcher.look(&jobs, in_front(&app)) {
            if let Err(error) = show(&app, &notice) {
                tracing::warn!(%error, "could not show a notification");
            }
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

#[cfg(windows)]
pub fn show(app: &AppHandle, notice: &Notice) -> windows::core::Result<()> {
    use std::sync::Mutex;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::HSTRING;

    // Letting go of one takes its click with it, so the last few are held.
    static SHOWN: Mutex<Vec<ToastNotification>> = Mutex::new(Vec::new());
    const HELD: usize = 20;

    let xml = XmlDocument::new()?;
    xml.LoadXml(&HSTRING::from(markup(notice)))?;
    let toast = ToastNotification::CreateToastNotification(&xml)?;
    let handle = app.clone();
    toast.Activated(&TypedEventHandler::new(move |_, _| {
        let app = handle.clone();
        let _ = handle.run_on_main_thread(move || crate::reveal_window(&app));
        Ok(())
    }))?;

    // The name the installer gives the Start menu entry, which is how Windows
    // knows whose notification it is.
    let name = HSTRING::from(app.config().identifier.as_str());
    ToastNotificationManager::CreateToastNotifierWithId(&name)?.Show(&toast)?;

    let mut shown = SHOWN.lock().unwrap_or_else(|poison| poison.into_inner());
    shown.push(toast);
    if shown.len() > HELD {
        shown.remove(0);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn show(_: &AppHandle, _: &Notice) -> Result<(), std::convert::Infallible> {
    Ok(())
}

/// The notice as Windows wants it. The names come from web pages, so what
/// they hold has to stay text.
fn markup(notice: &Notice) -> String {
    let safe = |text: &str| {
        text.chars()
            // Not allowed in XML at all, even escaped, and one of them would
            // cost the whole notification.
            .filter(|c| !c.is_control() || *c == '\n')
            .map(|c| match c {
                '&' => "&amp;".to_owned(),
                '<' => "&lt;".to_owned(),
                '>' => "&gt;".to_owned(),
                other => other.to_string(),
            })
            .collect::<String>()
    };
    format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text>\
         </binding></visual><audio silent=\"true\"/></toast>",
        safe(&notice.title),
        safe(&notice.body)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: u64, state: &str) -> JobStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "url": "https://example.invalid/x", "filename": format!("{id}.zip"),
            "output_dir": "D:/", "state": state, "downloaded": 0, "bytes_per_sec": 0.0,
            "connections": 0,
        }))
        .expect("a job")
    }

    fn titles(notices: &[Notice]) -> Vec<&str> {
        notices.iter().map(|notice| notice.title.as_str()).collect()
    }

    #[test]
    fn a_download_is_announced_when_it_is_taken_and_when_it_ends() {
        let mut watcher = Watcher::default();
        let taken = watcher.look(&[job(1, "queued")], false);
        assert_eq!(titles(&taken), ["Downloading with DivinePulse"]);
        assert_eq!(taken[0].body, "1.zip");
        assert!(watcher.look(&[job(1, "running")], false).is_empty(), "it was said already");
        assert_eq!(titles(&watcher.look(&[job(1, "completed")], false)), ["Download finished"]);
        assert!(watcher.look(&[job(1, "completed")], false).is_empty());
    }

    #[test]
    fn one_that_ends_between_two_looks_is_not_said_to_be_starting() {
        let mut watcher = Watcher::default();
        assert_eq!(titles(&watcher.look(&[job(1, "failed")], false)), ["Download stopped"]);
    }

    #[test]
    fn one_already_in_trouble_at_first_sight_was_still_taken() {
        let mut watcher = Watcher::default();
        let notices = watcher.look(&[job(1, "reconnecting")], false);
        assert_eq!(titles(&notices), ["Downloading with DivinePulse"]);
        assert!(watcher.look(&[job(1, "running")], false).is_empty());
    }

    #[test]
    fn what_was_there_before_the_app_was_is_not_news() {
        let mut watcher = Watcher::knowing([JobId(1), JobId(2)]);
        assert!(watcher.look(&[job(1, "running"), job(2, "queued")], false).is_empty());
        assert_eq!(watcher.look(&[job(1, "completed"), job(2, "queued")], false).len(), 1);
    }

    #[test]
    fn nothing_is_said_to_somebody_looking_at_the_list_nor_saved_up_for_later() {
        let mut watcher = Watcher::default();
        assert!(watcher.look(&[job(1, "running")], true).is_empty());
        assert!(watcher.look(&[job(1, "running")], false).is_empty());
    }

    #[test]
    fn one_that_is_here_already_is_said_to_be() {
        let mut watcher = Watcher::default();
        let mut repeat = job(1, "paused");
        repeat.already = Some(idm_ipc::AlreadyHave {
            when_ms: 0,
            path: "D:/1.zip".into(),
            there: true,
            downloaded: true,
        });
        let notices = watcher.look(&[repeat, job(2, "paused")], false);
        assert_eq!(titles(&notices), ["Already downloaded"], "and a paused one says nothing");
        // Answered, it is not news that it has started.
        assert!(watcher.look(&[job(1, "running"), job(2, "paused")], false).is_empty());
    }

    #[test]
    fn the_last_of_several_says_that_everything_is_done() {
        let mut watcher = Watcher::default();
        watcher.look(&[job(1, "running"), job(2, "queued"), job(3, "queued")], false);
        let first = watcher.look(&[job(1, "completed"), job(2, "running")], false);
        assert_eq!(titles(&first), ["Download finished"], "there is more to come");
        let last = watcher.look(&[job(1, "completed"), job(2, "completed")], false);
        assert_eq!(titles(&last), ["Everything is downloaded"]);
        assert_eq!(last[0].body, "2 downloads finished.");
        // Counted afresh from here, and one by itself is only that one.
        watcher.look(&[job(4, "running")], false);
        assert_eq!(titles(&watcher.look(&[job(4, "completed")], false)), ["Download finished"]);
    }

    #[test]
    fn one_that_stopped_is_not_passed_over_when_the_rest_are_done() {
        let mut watcher = Watcher::default();
        watcher.look(&[job(1, "running"), job(2, "reconnecting")], false);
        watcher.look(&[job(1, "completed"), job(2, "reconnecting")], false);
        let last = watcher.look(&[job(1, "completed"), job(2, "failed")], false);
        assert_eq!(titles(&last), ["Download stopped", "Nothing left to download"]);
        assert_eq!(last[1].body, "1 download finished, 1 stopped before the end.");
    }

    #[test]
    fn pausing_the_last_one_is_not_everything_done() {
        let mut watcher = Watcher::default();
        let jobs = |third| [job(1, "completed"), job(2, "completed"), job(3, third)];
        watcher.look(&jobs("running"), false);
        assert!(watcher.look(&jobs("paused"), false).is_empty());
    }

    #[test]
    fn many_at_once_are_one_notice() {
        let jobs: Vec<_> = (1..=5).map(|id| job(id, "queued")).collect();
        let notices = Watcher::default().look(&jobs, false);
        assert_eq!(titles(&notices), ["5 downloads added"]);
        assert_eq!(notices[0].body, "1.zip\n2.zip\n3.zip\nand 2 more");
    }

    #[test]
    fn a_name_from_a_web_page_stays_text() {
        let body = "a & b</text><image src='x'/>\u{1}.zip".to_owned();
        let xml = markup(&Notice { title: "t".into(), body });
        assert!(xml.contains("a &amp; b&lt;/text&gt;&lt;image src='x'/&gt;.zip"), "{xml}");
    }
}
