//! The only part of the server that writes to the database.
//!
//! Syncing to disk is slow, so everything that is waiting at the same time is
//! saved in one commit. Each write is confirmed only after that commit is on disk.

use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::Context;
use rusqlite::{Connection, TransactionBehavior};
use tokio::sync::{Notify, OwnedSemaphorePermit, mpsc, oneshot};

use crate::db::SCHEMA_VERSION;
use crate::outcome::Outcome;

const MAX_BATCH: usize = 64;
const MAX_WAITING: usize = 1024;

pub struct NewEvent {
    pub received_at: i64,
    pub important: bool,
    pub method: String,
    pub path: String,
    pub headers: Vec<u8>,
    pub body: Vec<u8>,
    /// Counts the body against the memory limit until it is saved.
    pub _memory: Option<OwnedSemaphorePermit>,
}

impl NewEvent {
    fn size(&self) -> usize {
        self.path.len() + self.headers.len() + self.body.len()
    }
}

/// One finished try to deliver a webhook.
#[derive(Clone, Debug)]
pub struct Attempt {
    pub delivery_id: i64,
    pub started_at: i64,
    pub outcome: Outcome,
    /// The start of the app's reply.
    pub reply: Vec<u8>,
    pub next: Next,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Next {
    Delivered,
    Failed,
    RetryAt(i64),
}

#[derive(Debug, PartialEq)]
pub struct NotSaved;

/// Everything that is saved besides new webhooks.
enum Change {
    Attempt(Attempt),
    AppIsDown {
        origin: String,
        since: i64,
        error: String,
    },
    AppIsUp,
}

type Reply<T> = oneshot::Sender<Result<T, NotSaved>>;

enum Job {
    Save(NewEvent, Reply<i64>),
    Change(Change, Reply<()>),
    Check(Reply<()>),
    Run(Box<dyn FnOnce(&mut Connection) + Send>),
}

#[derive(Clone)]
pub struct Writer {
    jobs: mpsc::Sender<Job>,
    saved: Arc<Notify>,
}

impl Writer {
    /// The thread ends when every `Writer` is dropped and all jobs are done.
    pub fn start(db: Connection) -> (Self, JoinHandle<()>) {
        let (jobs, waiting) = mpsc::channel(MAX_WAITING);
        let saved = Arc::new(Notify::new());
        let thread = thread::Builder::new()
            .name("writer".into())
            .spawn({
                let saved = saved.clone();
                move || run(db, waiting, &saved)
            })
            .expect("the system should allow one more thread");
        (Self { jobs, saved }, thread)
    }

    /// Returns the event's ID once it is safely on disk.
    pub async fn save(&self, event: NewEvent) -> Result<i64, NotSaved> {
        self.send(|reply| Job::Save(event, reply)).await
    }

    /// Finishes when a webhook was saved since the last time.
    pub async fn webhook_saved(&self) {
        self.saved.notified().await;
    }

    pub async fn record(&self, attempt: Attempt) -> Result<(), NotSaved> {
        self.change(Change::Attempt(attempt)).await
    }

    /// Only for people to see. Sending doesn't depend on it.
    pub async fn app_is_down(
        &self,
        origin: String,
        since: i64,
        error: String,
    ) -> Result<(), NotSaved> {
        self.change(Change::AppIsDown {
            origin,
            since,
            error,
        })
        .await
    }

    pub async fn app_is_up(&self) -> Result<(), NotSaved> {
        self.change(Change::AppIsUp).await
    }

    /// Finds out whether webhooks can be saved right now.
    pub async fn check(&self) -> Result<(), NotSaved> {
        self.send(Job::Check).await
    }

    /// Runs something else in between. Nothing can be saved until it is done.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Connection) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let (reply, result) = oneshot::channel();
        let work = Box::new(move |db: &mut Connection| _ = reply.send(work(db)));
        // An error here means the same as one below.
        let _ = self.jobs.send(Job::Run(work)).await;
        result.await.context("the database writer has stopped")
    }

    /// Finishes only if the writer thread stops, which means something is broken.
    pub async fn stopped(&self) {
        self.jobs.closed().await;
    }

    async fn change(&self, change: Change) -> Result<(), NotSaved> {
        self.send(|reply| Job::Change(change, reply)).await
    }

    async fn send<T>(&self, job: impl FnOnce(Reply<T>) -> Job) -> Result<T, NotSaved> {
        let (reply, result) = oneshot::channel();
        self.jobs.send(job(reply)).await.map_err(|_| NotSaved)?;
        result.await.unwrap_or(Err(NotSaved))
    }
}

fn run(mut db: Connection, mut waiting: mpsc::Receiver<Job>, saved: &Notify) {
    let mut events = Vec::new();
    let mut event_replies = Vec::new();
    let mut changes = Vec::new();
    let mut change_replies = Vec::new();
    let mut check_replies = Vec::new();
    let mut other_work = Vec::new();
    // The size of the largest webhook that could not be saved, until one of
    // that size fits again.
    let mut failed_size: Option<usize> = None;

    while let Some(first) = waiting.blocking_recv() {
        let mut next = Some(first);
        while let Some(job) = next {
            match job {
                Job::Save(event, reply) => {
                    events.push(event);
                    event_replies.push(reply);
                }
                Job::Change(change, reply) => {
                    changes.push(change);
                    change_replies.push(reply);
                }
                Job::Check(reply) => check_replies.push(reply),
                Job::Run(work) => other_work.push(work),
            }
            next = if events.len() + changes.len() < MAX_BATCH {
                waiting.try_recv().ok()
            } else {
                None
            };
        }

        let (ids, changed) = save(&mut db, &events, &changes);
        let largest = events.iter().map(NewEvent::size).max();
        // Free the memory before anyone hears that we're done.
        events.clear();
        changes.clear();

        // Whoever waits for these replies may have given up, which is fine.
        match ids {
            Ok(ids) => {
                if failed_size.is_some_and(|size| largest >= Some(size)) {
                    failed_size = None;
                }
                if !ids.is_empty() {
                    saved.notify_one();
                }
                for (reply, id) in event_replies.drain(..).zip(ids) {
                    let _ = reply.send(Ok(id));
                }
            }
            Err(error) => {
                let count = event_replies.len();
                tracing::error!("could not save {count} webhook(s): {error}");
                failed_size = failed_size.max(largest);
                for reply in event_replies.drain(..) {
                    let _ = reply.send(Err(NotSaved));
                }
            }
        }
        if let Err(error) = &changed {
            let count = change_replies.len();
            tracing::error!("could not save {count} delivery result(s): {error}");
        }
        answer(&mut change_replies, &changed);

        if !check_replies.is_empty() {
            let result = check(&db, failed_size);
            match &result {
                Ok(()) => failed_size = None,
                Err(error) => tracing::error!("webhooks can't be saved right now: {error}"),
            }
            answer(&mut check_replies, &result);
        }
        for work in other_work.drain(..) {
            work(&mut db);
        }
    }
}

fn answer(replies: &mut Vec<Reply<()>>, result: &rusqlite::Result<()>) {
    for reply in replies.drain(..) {
        let _ = reply.send(if result.is_ok() {
            Ok(())
        } else {
            Err(NotSaved)
        });
    }
}

/// Saves everything in one commit. If that fails, each kind gets its own, so that
/// one can't hold up the other. For example, a nearly full disk can have room for
/// a result, but not for a large webhook.
fn save(
    db: &mut Connection,
    events: &[NewEvent],
    changes: &[Change],
) -> (rusqlite::Result<Vec<i64>>, rusqlite::Result<()>) {
    if !events.is_empty()
        && !changes.is_empty()
        && let Ok(ids) = commit(db, events, changes)
    {
        return (Ok(ids), Ok(()));
    }
    (
        commit(db, events, &[]),
        commit(db, &[], changes).map(|_| ()),
    )
}

/// Saves everything or nothing.
fn commit(
    db: &mut Connection,
    events: &[NewEvent],
    changes: &[Change],
) -> rusqlite::Result<Vec<i64>> {
    if events.is_empty() && changes.is_empty() {
        return Ok(Vec::new());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = events
        .iter()
        .map(|event| insert(&tx, event))
        .collect::<rusqlite::Result<_>>()?;
    for change in changes {
        apply(&tx, change)?;
    }
    tx.commit()?;
    Ok(ids)
}

fn check(db: &Connection, failed_size: Option<usize>) -> rusqlite::Result<()> {
    match failed_size {
        // A real write, but of a value that is already there.
        None => db.pragma_update(None, "user_version", SCHEMA_VERSION),
        // A full disk can still have room for that, so try the size that failed.
        // This takes two commits, because SQLite doesn't write data that is
        // deleted in the same one.
        Some(size) => {
            db.execute(
                "INSERT INTO space_check VALUES (zeroblob(?))",
                [size as i64],
            )?;
            db.execute("DELETE FROM space_check", [])?;
            Ok(())
        }
    }
}

fn insert(db: &Connection, event: &NewEvent) -> rusqlite::Result<i64> {
    db.prepare_cached(
        "INSERT INTO events (received_at, method, path, headers, body) VALUES (?, ?, ?, ?, ?)",
    )?
    .execute((
        event.received_at,
        &event.method,
        &event.path,
        &event.headers,
        &event.body,
    ))?;
    let id = db.last_insert_rowid();

    db.prepare_cached(
        "INSERT INTO deliveries (event_id, kind, priority, next_attempt_at)
         VALUES (?, 'auto', ?, ?)",
    )?
    .execute((id, event.important, event.received_at))?;
    Ok(id)
}

fn apply(db: &Connection, change: &Change) -> rusqlite::Result<()> {
    match change {
        Change::Attempt(attempt) => record(db, attempt)?,
        Change::AppIsDown {
            origin,
            since,
            error,
        } => {
            db.execute(
                "INSERT OR REPLACE INTO targets (origin, down_since, last_error) VALUES (?, ?, ?)",
                (origin, since, error),
            )?;
        }
        Change::AppIsUp => {
            db.execute("DELETE FROM targets", [])?;
        }
    }
    Ok(())
}

/// Adds a finished try to a delivery that is still pending.
pub fn record(db: &Connection, attempt: &Attempt) -> rusqlite::Result<()> {
    let outcome = &attempt.outcome;
    let ended_at = attempt.started_at + outcome.duration_ms;
    let (state, next_attempt_at, finished_at) = match attempt.next {
        Next::Delivered => ("delivered", None, Some(ended_at)),
        Next::Failed => ("failed", None, Some(ended_at)),
        Next::RetryAt(at) => ("pending", Some(at), None),
    };
    let updated = db
        .prepare_cached(
            "UPDATE deliveries
             SET state = ?, attempts = attempts + 1,
                 next_attempt_at = coalesce(?, next_attempt_at), finished_at = ?
             WHERE id = ? AND state = 'pending'",
        )?
        .execute((state, next_attempt_at, finished_at, attempt.delivery_id))?;
    if updated == 0 {
        // Someone removed it from the file. An error here would come back
        // forever, because results are saved again until it works.
        return Ok(());
    }
    db.prepare_cached(
        "INSERT INTO attempts
           (delivery_id, started_at, duration_ms, status_code, error, response_body)
         VALUES (?, ?, ?, ?, ?, ?)",
    )?
    .execute((
        attempt.delivery_id,
        attempt.started_at,
        outcome.duration_ms,
        outcome.status,
        &outcome.error,
        &attempt.reply,
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn event(body: impl Into<Vec<u8>>) -> NewEvent {
        NewEvent {
            received_at: 1_700_000_000_000,
            important: false,
            method: "POST".into(),
            path: "/stripe?a=1".into(),
            headers: b"a: 1\r\n".to_vec(),
            body: body.into(),
            _memory: None,
        }
    }

    fn attempt(delivery_id: i64, status: u16, next: Next) -> Attempt {
        Attempt {
            delivery_id,
            started_at: 1_700_000_001_000,
            outcome: Outcome {
                status: Some(status),
                error: None,
                duration_ms: 38,
            },
            reply: b"ok".to_vec(),
            next,
        }
    }

    fn count(db: &Connection, sql: &str) -> i64 {
        db.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[tokio::test]
    async fn saves_the_event_with_one_waiting_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let (writer, thread) = Writer::start(db::open(&path).unwrap());

        let body = [0, 255, 10, 13];
        assert_eq!(writer.save(event(body)).await, Ok(1));

        // Visible to another connection as soon as it is confirmed.
        let db = db::open(&path).unwrap();
        let row: (i64, String, String, Vec<u8>, Vec<u8>) = db
            .query_row(
                "SELECT received_at, method, path, headers, body FROM events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                1_700_000_000_000,
                "POST".into(),
                "/stripe?a=1".into(),
                b"a: 1\r\n".to_vec(),
                body.to_vec()
            )
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM deliveries WHERE event_id = 1 AND state = 'pending'
                 AND kind = 'auto' AND priority = 0 AND attempts = 0
                 AND next_attempt_at = 1700000000000"
            ),
            1
        );

        drop(writer);
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn results_change_the_state_and_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let (writer, _thread) = Writer::start(db::open(&path).unwrap());
        let db = db::open(&path).unwrap();
        let delivery = |id: i64| -> (String, i64, i64, Option<i64>) {
            db.query_row(
                "SELECT state, attempts, next_attempt_at, finished_at FROM deliveries WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        };
        let received = 1_700_000_000_000;
        let ended = 1_700_000_001_038;
        for _ in 0..2 {
            writer.save(event("x")).await.unwrap();
        }

        let retry = attempt(1, 500, Next::RetryAt(1_700_000_003_000));
        writer.record(retry).await.unwrap();
        assert_eq!(delivery(1), ("pending".into(), 1, 1_700_000_003_000, None));

        let delivered = attempt(1, 200, Next::Delivered);
        writer.record(delivered.clone()).await.unwrap();
        let expected = ("delivered".into(), 2, 1_700_000_003_000, Some(ended));
        assert_eq!(delivery(1), expected);

        // Saving a result twice, or for a webhook that is gone, changes nothing.
        writer.record(delivered).await.unwrap();
        writer
            .record(attempt(99, 200, Next::Delivered))
            .await
            .unwrap();
        assert_eq!(delivery(1), expected);

        writer.record(attempt(2, 404, Next::Failed)).await.unwrap();
        assert_eq!(delivery(2), ("failed".into(), 1, received, Some(ended)));

        let history: String = db
            .query_row(
                "SELECT group_concat(delivery_id || ':' || status_code || ':' || duration_ms
                                     || ':' || CAST(response_body AS TEXT), ' ')
                 FROM attempts",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(history, "1:500:38:ok 1:200:38:ok 2:404:38:ok");
    }

    #[tokio::test]
    async fn a_large_webhook_that_does_not_fit_cannot_hold_up_a_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let mut full = db::open(&path).unwrap();
        commit(&mut full, &[event("x")], &[]).unwrap();
        let pages = count(&full, "PRAGMA page_count");
        full.pragma_update(None, "max_page_count", pages + 5)
            .unwrap();

        let result = Change::Attempt(attempt(1, 200, Next::Delivered));
        let (ids, changed) = save(&mut full, &[event(vec![1; 100_000])], &[result]);

        assert!(ids.is_err());
        assert_eq!(changed, Ok(()));
        let delivered = "SELECT count(*) FROM deliveries WHERE state = 'delivered'";
        assert_eq!(count(&full, delivered), 1);
        assert_eq!(count(&full, "SELECT count(*) FROM events"), 1);
    }

    #[tokio::test]
    async fn remembers_that_the_app_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let (writer, _thread) = Writer::start(db::open(&path).unwrap());
        let db = db::open(&path).unwrap();
        let since = "SELECT coalesce(max(down_since), 0) FROM targets";

        for time in [5, 6] {
            let app = "http://a".to_owned();
            writer
                .app_is_down(app, time, "refused".into())
                .await
                .unwrap();
            assert_eq!(count(&db, since), time);
        }
        writer.app_is_up().await.unwrap();
        assert_eq!(count(&db, since), 0);
    }

    #[tokio::test]
    async fn tells_when_a_webhook_was_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (writer, _thread) = Writer::start(db::open(&dir.path().join("hookjar.db")).unwrap());
        let soon = std::time::Duration::from_millis(50);

        // Also if nobody was waiting for it at that moment.
        writer.save(event("x")).await.unwrap();
        tokio::time::timeout(soon, writer.webhook_saved())
            .await
            .expect("should know about the webhook");

        // A result is not a new webhook.
        let result = attempt(1, 200, Next::Delivered);
        writer.record(result).await.unwrap();
        let more = tokio::time::timeout(soon, writer.webhook_saved()).await;
        assert!(more.is_err());
    }

    #[tokio::test]
    async fn every_webhook_in_a_burst_gets_its_own_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let (writer, _thread) = Writer::start(db::open(&path).unwrap());

        let tasks: Vec<_> = (0..500)
            .map(|n: i64| {
                let writer = writer.clone();
                tokio::spawn(async move { (n, writer.save(event(n.to_string())).await.unwrap()) })
            })
            .collect();

        let db = db::open(&path).unwrap();
        for task in tasks {
            let (n, id) = task.await.unwrap();
            let body: Vec<u8> = db
                .query_row("SELECT body FROM events WHERE id = ?", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(body, n.to_string().as_bytes());
        }
        assert_eq!(count(&db, "SELECT count(*) FROM events"), 500);
    }

    #[tokio::test]
    async fn a_full_disk_is_reported_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let full = db::open(&path).unwrap();
        // SQLite gives the same error for this limit as for a full disk.
        let pages = count(&full, "PRAGMA page_count");
        full.pragma_update(None, "max_page_count", pages + 2)
            .unwrap();
        let (writer, _thread) = Writer::start(full);

        assert_eq!(writer.save(event(vec![1; 100_000])).await, Err(NotSaved));

        let db = db::open(&path).unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM events"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM deliveries"), 0);

        // It keeps working for what still fits.
        assert_eq!(writer.save(event("small")).await, Ok(1));
    }

    #[tokio::test]
    async fn after_a_failed_save_the_check_fails_until_that_size_fits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let other = db::open(&path).unwrap();
        other
            .execute("INSERT INTO space_check VALUES (zeroblob(200000))", [])
            .unwrap();
        let full = db::open(&path).unwrap();
        let pages = count(&full, "PRAGMA page_count");
        full.pragma_update(None, "max_page_count", pages + 5)
            .unwrap();
        let (writer, _thread) = Writer::start(full);
        assert_eq!(writer.check().await, Ok(()));

        assert_eq!(writer.save(event(vec![1; 100_000])).await, Err(NotSaved));
        assert_eq!(writer.check().await, Err(NotSaved));
        // A small one that still fits doesn't mean that all is well.
        assert!(writer.save(event("small")).await.is_ok());
        assert_eq!(writer.check().await, Err(NotSaved));

        other.execute("DELETE FROM space_check", []).unwrap();
        assert_eq!(writer.check().await, Ok(()));
        assert!(writer.save(event(vec![1; 100_000])).await.is_ok());
        assert_eq!(count(&other, "SELECT count(*) FROM space_check"), 0);
    }

    #[tokio::test]
    async fn check_needs_a_database_that_can_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let (writer, _thread) = Writer::start(db::open(&path).unwrap());
        assert_eq!(writer.check().await, Ok(()));

        let read_only = db::open(&path).unwrap();
        read_only.pragma_update(None, "query_only", true).unwrap();
        let (writer, _thread) = Writer::start(read_only);
        assert_eq!(writer.check().await, Err(NotSaved));
    }
}
