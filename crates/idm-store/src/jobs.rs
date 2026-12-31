//! Jobs, and the history they become once they finish.
//!
//! One table, not two. A finished download differs from a running one only
//! by its state and the time it stopped, and splitting them means every
//! query either picks the wrong table or unions both — and a job moved
//! between tables at the moment of completion is a job that can be lost by a
//! crash in between.

use rusqlite::{OptionalExtension, Row, params};

use crate::{Result, Store, StoreError, now_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Completed,
    /// Stopped by a problem.
    Failed,
    /// Stopped because the user said so.
    ///
    /// Its own state rather than a `Failed` row carrying the word
    /// "cancelled" in its error column, which is what this was before. That
    /// arrangement meant the difference between a download that broke and one
    /// the user changed their mind about was a string comparison against an
    /// English word -- in a column that otherwise holds whatever the server
    /// said.
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(StoreError::Invalid(format!("unknown job state {other:?}"))),
        }
    }

    /// Whether the job has stopped for good.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Whether it stopped for good without arriving.
    ///
    /// What "Clear incomplete" clears, and the one place the three terminal
    /// states have to be counted rather than told apart.
    pub fn is_unfinished_end(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled)
    }

    /// Whether History should show it.
    ///
    /// Everything except the two states that mean something is happening to
    /// the download right now. A paused one belongs in both places and for
    /// different reasons: the Downloads tab holds it because it can still be
    /// resumed, and History holds it because "the downloads I never
    /// finished" is a question about the past that nothing else answers. A
    /// queued or running download has no business in an archive -- it has
    /// not been anywhere yet.
    pub fn is_archived(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// What a stopped download has to say for itself.
///
/// Three fields because they are read in three different places and must not
/// be allowed to collapse into one: `kind` is switched on, `summary` is the
/// line in the list, `detail` is what opens when somebody wants the truth.
/// See `idm_engine::failure` for where they are worked out.
#[derive(Debug, Clone, Copy)]
pub struct Outcome<'a> {
    /// A taxonomy code, such as `storage.insufficient_space`.
    pub kind: &'a str,
    /// One short line: "10.21 GB more space required".
    pub summary: &'a str,
    /// The full technical text.
    pub detail: &'a str,
}

/// What a caller supplies to record a new job.
///
/// No cookies field, deliberately: see the crate documentation.
#[derive(Debug, Clone, Default)]
pub struct NewJob {
    pub url: String,
    pub filename: String,
    pub output_dir: String,
    pub total: Option<u64>,
    pub category: Option<String>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    pub mime: Option<String>,
    pub queue_id: Option<i64>,
    /// Whether the request carried cookies.
    ///
    /// The cookies themselves are not kept — see the crate documentation —
    /// so this is the only trace of them, and it exists so that a job which
    /// needed them is not silently resumed into a 403 after a restart.
    pub needs_browser_auth: bool,
    /// Other addresses serving the same file.
    pub mirrors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StoredJob {
    pub id: i64,
    pub url: String,
    pub filename: String,
    pub output_dir: String,
    pub state: JobState,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
    pub category: Option<String>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
    pub mime: Option<String>,
    pub queue_id: Option<i64>,
    pub position: i64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub needs_browser_auth: bool,
    /// The taxonomy code, absent on rows written before it existed.
    pub error_kind: Option<String>,
    /// The short line. `error` keeps the full text behind it.
    pub error_summary: Option<String>,
    /// Other addresses this job may be fetched from. Empty for a row
    /// written before they were recorded, which is also what no mirrors
    /// looks like -- the two need not be told apart.
    pub mirrors: Vec<String>,
    /// Which files of a torrent were chosen, as stored JSON.
    ///
    /// `None` means nobody was asked, which is what makes the whole torrent
    /// the right answer on a resume. Kept as the raw text so a row written
    /// by a newer version -- or corrupted -- cannot stop a job being read
    /// at all; it is parsed where it is used.
    pub torrent_files: Option<String>,
    /// A cap on this download alone, in bytes per second; zero for none.
    pub speed_limit: i64,
    /// Which torrent in the torrent engine's records this job is, as the
    /// 40-character hex info hash.
    ///
    /// `None` for anything that is not a torrent, and for a torrent whose
    /// metadata has not arrived yet -- a magnet knows its hash from the
    /// start, but this is written when the rest of the metadata lands, so
    /// one row and one write say the whole thing.
    pub torrent_hash: Option<String>,
}

pub(crate) const COLUMNS: &str = "id, url, filename, output_dir, state, downloaded, total, error, category, \
                       referrer, user_agent, mime, queue_id, position, created_at_ms, \
                       updated_at_ms, finished_at_ms, needs_browser_auth, error_kind, \
                       error_summary, mirrors, torrent_files, speed_limit, torrent_hash";

/// Splits the stored form back into addresses.
///
/// Blank lines are dropped rather than becoming empty mirrors: an empty
/// address would be probed, refused and logged on every resume.
fn split_mirrors(stored: Option<&str>) -> Vec<String> {
    stored
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The stored form: one address per line, or nothing at all.
fn join_mirrors(mirrors: &[String]) -> Option<String> {
    if mirrors.is_empty() { None } else { Some(mirrors.join("\n")) }
}

pub(crate) fn read(row: &Row<'_>) -> rusqlite::Result<StoredJob> {
    Ok(StoredJob {
        id: row.get(0)?,
        url: row.get(1)?,
        filename: row.get(2)?,
        output_dir: row.get(3)?,
        // A row whose state does not parse is corrupt rather than merely
        // unexpected, so it fails here instead of being silently coerced.
        state: JobState::parse(&row.get::<_, String>(4)?).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, error.into())
        })?,
        downloaded: row.get::<_, i64>(5)? as u64,
        total: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
        error: row.get(7)?,
        category: row.get(8)?,
        referrer: row.get(9)?,
        user_agent: row.get(10)?,
        mime: row.get(11)?,
        queue_id: row.get(12)?,
        position: row.get(13)?,
        created_at_ms: row.get::<_, i64>(14)? as u64,
        updated_at_ms: row.get::<_, i64>(15)? as u64,
        finished_at_ms: row.get::<_, Option<i64>>(16)?.map(|v| v as u64),
        needs_browser_auth: row.get::<_, i64>(17)? != 0,
        error_kind: row.get(18)?,
        error_summary: row.get(19)?,
        mirrors: split_mirrors(row.get::<_, Option<String>>(20)?.as_deref()),
        torrent_files: row.get(21)?,
        speed_limit: row.get(22)?,
        torrent_hash: row.get(23)?,
    })
}

impl Store {
    /// Records a new job, queued, and returns its id.
    pub fn add_job(&self, job: &NewJob) -> Result<i64> {
        let now = now_ms();
        let conn = self.conn();
        conn.prepare_cached(
            "INSERT INTO jobs (url, filename, output_dir, state, total, category, referrer,
                               user_agent, mime, queue_id, position, created_at_ms,
                               updated_at_ms, needs_browser_auth, mirrors)
             VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6, ?7, ?8, ?9,
                     COALESCE((SELECT MAX(position) + 1 FROM jobs WHERE queue_id IS ?9), 0),
                     ?10, ?10, ?11, ?12)",
        )?
        .execute(params![
            job.url,
            job.filename,
            job.output_dir,
            job.total.map(|v| v as i64),
            job.category,
            job.referrer,
            job.user_agent,
            job.mime,
            job.queue_id,
            now as i64,
            job.needs_browser_auth as i64,
            join_mirrors(&job.mirrors),
        ])?;
        Ok(conn.last_insert_rowid())
    }

    pub fn job(&self, id: i64) -> Result<Option<StoredJob>> {
        let conn = self.conn();
        let mut statement =
            conn.prepare_cached(&format!("SELECT {COLUMNS} FROM jobs WHERE id = ?1"))?;
        Ok(statement.query_row(params![id], read).optional()?)
    }

    /// Progress only. Kept separate from state changes because it is called
    /// often and must stay a single cheap write.
    pub fn update_progress(&self, id: i64, downloaded: u64, total: Option<u64>) -> Result<()> {
        let conn = self.conn();
        conn.prepare_cached(
            "UPDATE jobs
                SET downloaded = ?2,
                    total = COALESCE(?3, total),
                    updated_at_ms = ?4
              WHERE id = ?1",
        )?
        .execute(params![
            id,
            downloaded as i64,
            total.map(|v| v as i64),
            now_ms() as i64
        ])?;
        Ok(())
    }

    /// How far an unfinished job has got, written down as it goes.
    ///
    /// Leaves a finished row alone. This is called on a timer with a figure
    /// read a moment earlier, and a download can land in that moment; the
    /// last word on its size belongs to whoever recorded it landing.
    pub fn note_progress(&self, id: i64, downloaded: u64, total: Option<u64>) -> Result<()> {
        self.conn()
            .prepare_cached(
                "UPDATE jobs
                    SET downloaded = ?2, total = COALESCE(?3, total), updated_at_ms = ?4
                  WHERE id = ?1 AND finished_at_ms IS NULL",
            )?
            .execute(params![id, downloaded as i64, total.map(|v| v as i64), now_ms() as i64])?;
        Ok(())
    }

    /// Records what a row turned out to be called, and where it went.
    ///
    /// For the one case where a download knows neither when it starts: a
    /// magnet link carries an info hash, and both the name and -- because the
    /// folder is chosen from what the torrent contains -- the destination are
    /// settled only once the swarm supplies the metadata. Without this the
    /// history would keep the placeholder for good and point Open folder at
    /// the wrong place.
    /// Records a cap on one download, so a resume keeps it.
    pub fn set_job_limit(&self, id: i64, bytes_per_sec: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET speed_limit = ?1 WHERE id = ?2",
            rusqlite::params![bytes_per_sec, id],
        )?;
        Ok(())
    }

    /// Records which files of a torrent were chosen, so a resume keeps them.
    ///
    /// Without this a restart re-asks at best, and at worst quietly starts
    /// fetching the files somebody had deliberately left out.
    pub fn set_torrent_files(&self, id: i64, files: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET torrent_files = ?1 WHERE id = ?2",
            rusqlite::params![files, id],
        )?;
        Ok(())
    }

    /// Records which torrent in the torrent engine's own records this is.
    ///
    /// Written once, when the metadata arrives and the job learns its real
    /// name. Its only reader is the sweep at startup that forgets torrents
    /// no unfinished download claims -- without this the engine's resume
    /// folder grows without limit and every torrent ever finished is
    /// re-announced on every launch.
    pub fn set_torrent_hash(&self, id: i64, hash: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET torrent_hash = ?1 WHERE id = ?2",
            rusqlite::params![hash, id],
        )?;
        Ok(())
    }

    pub fn set_job_destination(&self, id: i64, filename: &str, output_dir: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET filename = ?1, output_dir = ?2 WHERE id = ?3",
            rusqlite::params![filename, output_dir, id],
        )?;
        Ok(())
    }

    /// Records a new address for a download whose old one stopped working.
    ///
    /// The address is the one thing about a stored download that can go stale
    /// on its own: a signed CDN link is good for an hour or two and the bytes
    /// on disk outlive it by days. Writing the replacement here means a
    /// download picked up from History a second time starts from the address
    /// that worked rather than the one that expired.
    pub fn set_job_url(&self, id: i64, url: &str) -> Result<()> {
        self.conn()
            .execute("UPDATE jobs SET url = ?1 WHERE id = ?2", rusqlite::params![url, id])?;
        Ok(())
    }

    /// Moves a job to a new state, with what stopped it if anything did.
    ///
    /// Passing `None` clears all three failure columns, which is what a retry
    /// needs: a row going back into flight must not keep the reason it
    /// stopped last time, or History would show a live download explaining
    /// itself in the past tense.
    ///
    /// A failure puts the job on the list of ones somebody has yet to deal
    /// with, and every other state takes it off; see [`Store::unlist_job`].
    pub fn set_job_state(
        &self,
        id: i64,
        state: JobState,
        outcome: Option<Outcome<'_>>,
    ) -> Result<()> {
        let now = now_ms();
        let conn = self.conn();
        conn.prepare_cached(
            "UPDATE jobs
                SET state = ?2,
                    error = ?3,
                    error_kind = ?4,
                    error_summary = ?5,
                    updated_at_ms = ?6,
                    finished_at_ms = CASE WHEN ?7 THEN ?6 ELSE NULL END,
                    listed = ?8
              WHERE id = ?1",
        )?
        .execute(params![
            id,
            state.as_str(),
            outcome.map(|outcome| outcome.detail),
            outcome.map(|outcome| outcome.kind),
            outcome.map(|outcome| outcome.summary),
            now as i64,
            state.is_finished(),
            state == JobState::Failed
        ])?;
        Ok(())
    }

    /// Records that a failure has been read and waved away.
    ///
    /// Nothing else about the row changes: it did fail, for the reason it
    /// says, and History goes on saying so.
    pub fn unlist_job(&self, id: i64) -> Result<()> {
        self.conn().execute("UPDATE jobs SET listed = 0 WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Records where a job stands in the order downloads are started in.
    pub fn set_job_position(&self, id: i64, position: i64) -> Result<()> {
        self.conn()
            .prepare_cached("UPDATE jobs SET position = ?2 WHERE id = ?1")?
            .execute(params![id, position])?;
        Ok(())
    }

    /// Jobs that have not finished, in the order they are to be started.
    pub fn unfinished_jobs(&self) -> Result<Vec<StoredJob>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM jobs
              WHERE state IN ('queued', 'running', 'paused')
              ORDER BY position, created_at_ms, id"
        ))?;
        let rows = statement.query_map([], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// What belongs on the Downloads list when the engine starts: everything
    /// unfinished, and the failures nobody has dealt with yet.
    ///
    /// Beside [`Store::unfinished_jobs`] rather than instead of it, because
    /// "what is left to do" is still its own question -- it is what an
    /// exported list holds.
    pub fn jobs_to_restore(&self) -> Result<Vec<StoredJob>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM jobs
              WHERE state IN ('queued', 'running', 'paused')
                 OR (state = 'failed' AND listed = 1)
              ORDER BY position, created_at_ms, id"
        ))?;
        let rows = statement.query_map([], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The archive, most recent first.
    ///
    /// Not only finished jobs. A download the user stopped and never came
    /// back to never gets a `finished_at_ms`, so the old predicate left it
    /// out of History entirely -- which made "Incomplete" a category with
    /// nothing in it, and left the one question an archive is for ("what did
    /// I never finish?") unanswerable.
    ///
    /// Ordering falls back to `updated_at_ms` for exactly those rows: it is
    /// when the download last did anything, which is the only honest date to
    /// file it under.
    pub fn history(&self, limit: u32) -> Result<Vec<StoredJob>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM jobs
              WHERE state NOT IN ('queued', 'running')
              ORDER BY COALESCE(finished_at_ms, updated_at_ms) DESC
              LIMIT ?1"
        ))?;
        let rows =
            statement.query_map(params![limit], read)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Finished downloads from this address or of this torrent, and any whose
    /// name `named` recognises. The most recent first.
    ///
    /// The name is decided by the caller, who knows which differences between
    /// two of them mean nothing.
    pub fn finished_downloads(
        &self,
        url: &str,
        torrent_hash: Option<&str>,
        named: impl Fn(&str) -> bool,
    ) -> Result<Vec<StoredJob>> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM jobs
              WHERE state = 'completed'
              ORDER BY finished_at_ms DESC, id DESC"
        ))?;
        let mut rows = statement.query([])?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            // Looked at where it lies: the history may be thousands long, and
            // one or two of them are worth copying out.
            let theirs = |column| row.get_ref(column).ok().and_then(|value| value.as_str().ok());
            let hash = theirs(23);
            if theirs(1) == Some(url)
                || (hash.is_some() && hash == torrent_hash)
                || theirs(2).is_some_and(&named)
            {
                found.push(read(row)?);
            }
        }
        Ok(found)
    }

    /// Puts jobs the engine was working on when it stopped back in the queue.
    ///
    /// Called once at startup. Nothing is working on them now, and leaving
    /// the row saying otherwise would show the user a download that appears
    /// to be progressing and never will. The bytes and the resume journal are
    /// untouched.
    ///
    /// Queued and not paused, because paused is what a person did. When both
    /// ended up as `paused` nothing could tell them apart, and everything
    /// somebody had deliberately stopped started again with the app.
    pub fn requeue_interrupted(&self) -> Result<usize> {
        let conn = self.conn();
        let moved = conn.execute(
            "UPDATE jobs SET state = 'queued', updated_at_ms = ?1 WHERE state = 'running'",
            params![now_ms() as i64],
        )?;
        if moved > 0 {
            tracing::info!(jobs = moved, "put interrupted downloads back in the queue");
        }
        Ok(moved)
    }

    pub fn remove_job(&self, id: i64) -> Result<bool> {
        let conn = self.conn();
        Ok(conn.execute("DELETE FROM jobs WHERE id = ?1", params![id])? > 0)
    }

    /// Forgets finished jobs. Running ones are left alone.
    pub fn clear_history(&self) -> Result<usize> {
        let conn = self.conn();
        Ok(conn.execute("DELETE FROM jobs WHERE finished_at_ms IS NOT NULL", [])?)
    }

    /// Forgets only the finished jobs that did not complete — cancelled and
    /// failed downloads, never a finished one, so a bulk clear here cannot
    /// lose a file the user can still find.
    pub fn clear_incomplete_history(&self) -> Result<usize> {
        let conn = self.conn();
        Ok(conn.execute(
            // Both terminal states that are not an arrival. When cancelling
            // merely wrote 'failed' with a word in the error column, this read
            // `state = 'failed'` and happened to be right; now that cancelled
            // rows say so, that predicate would quietly start leaving them
            // behind.
            "DELETE FROM jobs
              WHERE finished_at_ms IS NOT NULL AND state IN ('failed', 'cancelled')",
            [],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_job() -> NewJob {
        NewJob {
            url: "https://example.invalid/big.bin".into(),
            filename: "big.bin".into(),
            output_dir: "D:/downloads".into(),
            total: Some(1 << 20),
            ..Default::default()
        }
    }

    #[test]
    fn a_torrent_hash_round_trips_and_a_job_without_one_says_so() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        // Nothing claims a torrent until something says it does. The
        // startup sweep forgets what no row claims, so a job that silently
        // grew a hash it never had would make it forget the wrong thing.
        assert!(store.job(id).unwrap().unwrap().torrent_hash.is_none());

        let hash = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        store.set_torrent_hash(id, hash).unwrap();
        assert_eq!(store.job(id).unwrap().unwrap().torrent_hash.as_deref(), Some(hash));
    }

    #[test]
    fn unfinished_jobs_come_back_in_the_order_they_were_put_in() {
        let store = Store::in_memory().unwrap();
        let ids: Vec<i64> = (0..3).map(|_| store.add_job(&a_job()).unwrap()).collect();
        let order = |store: &Store| -> Vec<i64> {
            store.unfinished_jobs().unwrap().iter().map(|job| job.id).collect()
        };
        assert_eq!(order(&store), ids, "untouched, that is the order they were added in");

        store.set_job_position(ids[2], -1).unwrap();
        assert_eq!(order(&store), [ids[2], ids[0], ids[1]]);
    }

    #[test]
    fn progress_noted_late_does_not_overwrite_a_finished_download() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        store.note_progress(id, 700, Some(1_000)).unwrap();
        assert_eq!(store.job(id).unwrap().unwrap().downloaded, 700);

        store.set_job_state(id, JobState::Completed, None).unwrap();
        store.update_progress(id, 1_000, Some(1_000)).unwrap();
        store.note_progress(id, 990, Some(1_000)).unwrap();
        assert_eq!(store.job(id).unwrap().unwrap().downloaded, 1_000);
    }

    #[test]
    fn mirrors_survive_a_round_trip() {
        let store = Store::in_memory().unwrap();
        let mirrors =
            vec!["https://a.invalid/big.bin".to_owned(), "https://b.invalid/big.bin".to_owned()];
        let id = store.add_job(&NewJob { mirrors: mirrors.clone(), ..a_job() }).unwrap();
        assert_eq!(store.job(id).unwrap().unwrap().mirrors, mirrors);
    }

    #[test]
    fn a_job_with_no_mirrors_reads_back_as_none_rather_than_one_empty_one() {
        // An empty string in the column would come back as a single blank
        // address, which would then be probed and refused on every resume.
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        assert!(store.job(id).unwrap().unwrap().mirrors.is_empty());
    }

    #[test]
    fn the_stored_form_is_one_address_per_line() {
        assert_eq!(join_mirrors(&[]), None);
        assert_eq!(join_mirrors(&["a".to_owned()]), Some("a".to_owned()));
        assert_eq!(join_mirrors(&["a".to_owned(), "b".to_owned()]), Some("a\nb".to_owned()));

        assert!(split_mirrors(None).is_empty());
        assert!(split_mirrors(Some("")).is_empty());
        // Blank and whitespace-only lines are not addresses.
        assert_eq!(split_mirrors(Some("a\n\n  \nb\n")), vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn a_new_job_starts_queued() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        let job = store.job(id).unwrap().unwrap();
        assert_eq!(job.state, JobState::Queued);
        assert_eq!(job.downloaded, 0);
        assert!(job.finished_at_ms.is_none());
    }

    #[test]
    fn progress_updates_without_touching_state() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        store.set_job_state(id, JobState::Running, None).unwrap();
        store.update_progress(id, 4096, None).unwrap();

        let job = store.job(id).unwrap().unwrap();
        assert_eq!(job.downloaded, 4096);
        assert_eq!(job.state, JobState::Running);
        assert_eq!(job.total, Some(1 << 20), "a None total must not erase a known one");
    }

    #[test]
    fn finishing_stamps_a_time_and_unfinishing_clears_it() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();

        store.set_job_state(id, JobState::Completed, None).unwrap();
        assert!(store.job(id).unwrap().unwrap().finished_at_ms.is_some());

        // Retrying a failed download puts it back in flight; a stale finish
        // time would keep it in the history list for ever.
        store.set_job_state(id, JobState::Running, None).unwrap();
        assert!(store.job(id).unwrap().unwrap().finished_at_ms.is_none());
    }

    fn a_reason() -> Outcome<'static> {
        Outcome {
            kind: "storage.insufficient_space",
            summary: "10.21 GB more space required",
            detail: "not enough space on D:\\: needs 178 GB and 168 GB is free",
        }
    }

    #[test]
    fn a_failure_keeps_its_reason_in_all_three_parts() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        store.set_job_state(id, JobState::Failed, Some(a_reason())).unwrap();

        let job = store.job(id).unwrap().unwrap();
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.error_kind.as_deref(), Some("storage.insufficient_space"));
        assert_eq!(job.error_summary.as_deref(), Some("10.21 GB more space required"));
        assert!(job.error.as_deref().unwrap().contains("168 GB is free"));
    }

    #[test]
    fn retrying_a_failed_download_does_not_carry_its_old_reason_forward() {
        // Otherwise a download running again still has yesterday's failure
        // attached, and the interface has no way to tell that it is stale.
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        store.set_job_state(id, JobState::Failed, Some(a_reason())).unwrap();
        store.set_job_state(id, JobState::Running, None).unwrap();

        let job = store.job(id).unwrap().unwrap();
        assert!(job.error.is_none());
        assert!(job.error_kind.is_none());
        assert!(job.error_summary.is_none());
    }

    #[test]
    fn a_cancelled_download_is_its_own_state_and_is_finished() {
        // It used to be a Failed row whose error column held the word
        // "cancelled", so anything wanting to tell the two apart had to
        // compare strings with what the server might also have said.
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        store.set_job_state(id, JobState::Cancelled, None).unwrap();

        let job = store.job(id).unwrap().unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert!(job.state.is_finished(), "it belongs in History");
        assert!(job.finished_at_ms.is_some());
        assert!(job.error.is_none(), "nothing went wrong, so there is nothing to say");
        assert_eq!(store.history(10).unwrap().len(), 1);
    }

    #[test]
    fn a_failure_stays_on_the_list_until_it_is_dealt_with() {
        let store = Store::in_memory().unwrap();
        let id = store.add_job(&a_job()).unwrap();
        let on_the_list = |store: &Store| {
            store.jobs_to_restore().unwrap().iter().map(|job| job.id).collect::<Vec<_>>()
        };
        let broke = Outcome { kind: "url.expired", summary: "Link expired", detail: "403" };

        store.set_job_state(id, JobState::Failed, Some(broke)).unwrap();
        assert_eq!(on_the_list(&store), vec![id]);
        assert!(store.unfinished_jobs().unwrap().is_empty(), "though it is not unfinished");

        store.unlist_job(id).unwrap();
        assert!(on_the_list(&store).is_empty());
        let row = store.job(id).unwrap().unwrap();
        assert_eq!(row.state, JobState::Failed, "dismissing is not another outcome");
        assert_eq!(row.error_summary.as_deref(), Some("Link expired"));

        // Failing again is a new thing to read.
        store.set_job_state(id, JobState::Running, None).unwrap();
        store.set_job_state(id, JobState::Failed, Some(broke)).unwrap();
        assert_eq!(on_the_list(&store), vec![id]);

        store.set_job_state(id, JobState::Cancelled, None).unwrap();
        assert!(on_the_list(&store).is_empty(), "a cancelled one was a decision");
    }

    #[test]
    fn history_and_unfinished_do_not_overlap() {
        let store = Store::in_memory().unwrap();
        let done = store.add_job(&a_job()).unwrap();
        let going = store.add_job(&a_job()).unwrap();
        store.set_job_state(done, JobState::Completed, None).unwrap();
        store.set_job_state(going, JobState::Running, None).unwrap();

        let unfinished: Vec<i64> = store.unfinished_jobs().unwrap().iter().map(|j| j.id).collect();
        let finished: Vec<i64> = store.history(50).unwrap().iter().map(|j| j.id).collect();
        assert_eq!(unfinished, vec![going]);
        assert_eq!(finished, vec![done]);
    }

    #[test]
    fn a_download_running_when_the_engine_died_goes_back_in_the_queue() {
        // Otherwise the user is shown a download that looks live and will
        // never move, with no way to tell it from one that is.
        let store = Store::in_memory().unwrap();
        let running = store.add_job(&a_job()).unwrap();
        let queued = store.add_job(&a_job()).unwrap();
        let done = store.add_job(&a_job()).unwrap();
        let held = store.add_job(&a_job()).unwrap();
        store.set_job_state(running, JobState::Running, None).unwrap();
        store.set_job_state(done, JobState::Completed, None).unwrap();
        store.set_job_state(held, JobState::Paused, None).unwrap();

        assert_eq!(store.requeue_interrupted().unwrap(), 1);

        assert_eq!(store.job(running).unwrap().unwrap().state, JobState::Queued);
        assert_eq!(store.job(held).unwrap().unwrap().state, JobState::Paused, "a person did that");
        assert_eq!(store.job(queued).unwrap().unwrap().state, JobState::Queued);
        assert_eq!(store.job(done).unwrap().unwrap().state, JobState::Completed);
    }

    #[test]
    fn clearing_history_leaves_live_downloads_alone() {
        let store = Store::in_memory().unwrap();
        let done = store.add_job(&a_job()).unwrap();
        let going = store.add_job(&a_job()).unwrap();
        store.set_job_state(done, JobState::Completed, None).unwrap();
        store.set_job_state(going, JobState::Running, None).unwrap();

        assert_eq!(store.clear_history().unwrap(), 1);
        assert!(store.job(done).unwrap().is_none());
        assert!(store.job(going).unwrap().is_some());
    }

    #[test]
    fn clearing_incomplete_history_leaves_finished_downloads_alone() {
        let store = Store::in_memory().unwrap();
        let done = store.add_job(&a_job()).unwrap();
        let cancelled = store.add_job(&a_job()).unwrap();
        let going = store.add_job(&a_job()).unwrap();
        let broke = store.add_job(&a_job()).unwrap();
        store.set_job_state(done, JobState::Completed, None).unwrap();
        store.set_job_state(cancelled, JobState::Cancelled, None).unwrap();
        store.set_job_state(broke, JobState::Failed, Some(a_reason())).unwrap();
        store.set_job_state(going, JobState::Running, None).unwrap();

        // Both kinds of unfinished end, which is the whole point: clearing
        // must not depend on which of them a row happens to be.
        assert_eq!(store.clear_incomplete_history().unwrap(), 2);
        assert!(store.job(done).unwrap().is_some(), "a finished download must survive");
        assert!(store.job(cancelled).unwrap().is_none());
        assert!(store.job(broke).unwrap().is_none());
        assert!(store.job(going).unwrap().is_some(), "a running download must survive");
    }

    #[test]
    fn a_download_the_user_stopped_and_left_is_in_the_archive() {
        // The question an archive exists to answer -- "what did I never
        // finish?" -- had no answer while History meant `finished_at_ms IS
        // NOT NULL`, because a paused download never gets one.
        let store = Store::in_memory().unwrap();
        let paused = store.add_job(&a_job()).unwrap();
        let running = store.add_job(&a_job()).unwrap();
        store.set_job_state(paused, JobState::Paused, None).unwrap();
        store.set_job_state(running, JobState::Running, None).unwrap();

        let archived: Vec<i64> = store.history(50).unwrap().iter().map(|job| job.id).collect();
        assert_eq!(archived, vec![paused], "a paused download is in the archive");
        // And still in the work list, because it can still be resumed. The
        // two lists answer different questions and may both say yes.
        let live: Vec<i64> = store.unfinished_jobs().unwrap().iter().map(|job| job.id).collect();
        assert!(live.contains(&paused));
        assert!(live.contains(&running));
    }

    #[test]
    fn clearing_incomplete_history_spares_a_download_that_can_still_be_resumed() {
        // A paused row shows as Incomplete, but it is live work: deleting it
        // would take a resumable download out of the Downloads tab as a side
        // effect of tidying a list.
        let store = Store::in_memory().unwrap();
        let paused = store.add_job(&a_job()).unwrap();
        let cancelled = store.add_job(&a_job()).unwrap();
        store.set_job_state(paused, JobState::Paused, None).unwrap();
        store.set_job_state(cancelled, JobState::Cancelled, None).unwrap();

        assert_eq!(store.clear_incomplete_history().unwrap(), 1);
        assert!(store.job(paused).unwrap().is_some(), "a resumable download must survive");
        assert!(store.job(cancelled).unwrap().is_none());
    }

    #[test]
    fn history_is_newest_first_and_bounded() {
        let store = Store::in_memory().unwrap();
        for _ in 0..5 {
            let id = store.add_job(&a_job()).unwrap();
            store.set_job_state(id, JobState::Completed, None).unwrap();
        }
        assert_eq!(store.history(3).unwrap().len(), 3);
    }

    #[test]
    fn an_unknown_job_is_absent_rather_than_an_error() {
        let store = Store::in_memory().unwrap();
        assert!(store.job(404).unwrap().is_none());
        assert!(!store.remove_job(404).unwrap());
    }
}
