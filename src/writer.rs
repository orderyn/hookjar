//! The only part of the server that writes to the database.
//!
//! Syncing to disk is slow, so webhooks that are waiting at the same time are
//! saved in one commit. Each one is confirmed only after that commit is on disk.

use std::thread::{self, JoinHandle};

use rusqlite::{Connection, TransactionBehavior};
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot};

use crate::db::SCHEMA_VERSION;

const MAX_BATCH: usize = 64;
const MAX_WAITING: usize = 1024;

pub struct NewEvent {
    pub received_at: i64,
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

#[derive(Debug, PartialEq)]
pub struct NotSaved;

type Reply<T> = oneshot::Sender<Result<T, NotSaved>>;

enum Job {
    Save(NewEvent, Reply<i64>),
    Check(Reply<()>),
}

#[derive(Clone)]
pub struct Writer {
    jobs: mpsc::Sender<Job>,
}

impl Writer {
    /// The thread ends when every `Writer` is dropped and all jobs are done.
    pub fn start(db: Connection) -> (Self, JoinHandle<()>) {
        let (jobs, waiting) = mpsc::channel(MAX_WAITING);
        let thread = thread::Builder::new()
            .name("writer".into())
            .spawn(move || run(db, waiting))
            .expect("the system should allow one more thread");
        (Self { jobs }, thread)
    }

    /// Returns the event's ID once it is safely on disk.
    pub async fn save(&self, event: NewEvent) -> Result<i64, NotSaved> {
        self.send(|reply| Job::Save(event, reply)).await
    }

    /// Finds out whether webhooks can be saved right now.
    pub async fn check(&self) -> Result<(), NotSaved> {
        self.send(Job::Check).await
    }

    /// Finishes only if the writer thread stops, which means something is broken.
    pub async fn stopped(&self) {
        self.jobs.closed().await;
    }

    async fn send<T>(&self, job: impl FnOnce(Reply<T>) -> Job) -> Result<T, NotSaved> {
        let (reply, result) = oneshot::channel();
        self.jobs.send(job(reply)).await.map_err(|_| NotSaved)?;
        result.await.unwrap_or(Err(NotSaved))
    }
}

fn run(mut db: Connection, mut waiting: mpsc::Receiver<Job>) {
    let mut events = Vec::new();
    let mut event_replies = Vec::new();
    let mut check_replies = Vec::new();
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
                Job::Check(reply) => check_replies.push(reply),
            }
            next = if events.len() < MAX_BATCH {
                waiting.try_recv().ok()
            } else {
                None
            };
        }

        // The receivers may have given up waiting, so failed replies are fine.
        if !events.is_empty() {
            let largest = events.iter().map(NewEvent::size).max().unwrap_or(0);
            let count = events.len();
            let saved = save_all(&mut db, &events);
            // Free the memory before anyone hears that we're done.
            events.clear();
            match saved {
                Ok(ids) => {
                    if failed_size.is_some_and(|size| largest >= size) {
                        failed_size = None;
                    }
                    for (reply, id) in event_replies.drain(..).zip(ids) {
                        let _ = reply.send(Ok(id));
                    }
                }
                Err(error) => {
                    tracing::error!("could not save {count} webhook(s): {error}");
                    failed_size = failed_size.max(Some(largest));
                    for reply in event_replies.drain(..) {
                        let _ = reply.send(Err(NotSaved));
                    }
                }
            }
        }

        if !check_replies.is_empty() {
            let result = check(&db, failed_size);
            match &result {
                Ok(()) => failed_size = None,
                Err(error) => tracing::error!("webhooks can't be saved right now: {error}"),
            }
            for reply in check_replies.drain(..) {
                let _ = reply.send(if result.is_ok() {
                    Ok(())
                } else {
                    Err(NotSaved)
                });
            }
        }
    }
}

/// Saves everything or nothing.
fn save_all(db: &mut Connection, events: &[NewEvent]) -> rusqlite::Result<Vec<i64>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = events
        .iter()
        .map(|event| insert(&tx, event))
        .collect::<rusqlite::Result<_>>()?;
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
        "INSERT INTO deliveries (event_id, kind, next_attempt_at) VALUES (?, 'auto', ?)",
    )?
    .execute((id, event.received_at))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn event(body: impl Into<Vec<u8>>) -> NewEvent {
        NewEvent {
            received_at: 1_700_000_000_000,
            method: "POST".into(),
            path: "/stripe?a=1".into(),
            headers: b"a: 1\r\n".to_vec(),
            body: body.into(),
            _memory: None,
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
                 AND kind = 'auto' AND attempts = 0 AND next_attempt_at = 1700000000000"
            ),
            1
        );

        drop(writer);
        thread.join().unwrap();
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
