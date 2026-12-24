//! Deletes old webhooks and gives their disk space back.
//!
//! A webhook that is still waiting is never deleted, however old it is. All work is
//! done in short steps, because the server can't save anything during one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior};
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep};

use crate::db;
use crate::time::now_ms;
use crate::writer::Writer;

const EVERY: Duration = Duration::from_secs(60 * 60);
/// How long one step may take, without the commit.
const STEP_TIME: Duration = Duration::from_millis(10);
/// How many webhooks or pages one step may handle. SQLite first writes all changes to
/// its log file, and on a nearly full disk there is no room for a large step.
const STEP_SIZE: usize = 100;

/// Only finds candidates. `DELETE` decides.
const FIND: &str = "SELECT event_id FROM deliveries
     WHERE state = ? AND state <> 'pending' AND finished_at < ?
     ORDER BY finished_at DESC";

/// The newest delivery decides, without test sends.
const DELETE: &str = "DELETE FROM events WHERE id = ?1
     AND NOT EXISTS (SELECT 1 FROM deliveries WHERE event_id = ?1 AND state = 'pending')
     AND (SELECT finished_at < CASE state WHEN 'delivered' THEN ?2 WHEN 'failed' THEN ?3 END
          FROM deliveries WHERE event_id = ?1 AND sent_to IS NULL
          ORDER BY id DESC LIMIT 1)";

/// How long finished webhooks are kept.
#[derive(Clone, Copy, Debug)]
pub struct Keep {
    pub delivered: Duration,
    pub failed: Duration,
}

/// Webhooks that were finished before these times are old.
#[derive(Clone, Copy, Debug)]
struct Limits {
    delivered: i64,
    failed: i64,
}

impl Keep {
    fn limits(&self, now: i64) -> Limits {
        let before = |time: Duration| {
            let ms = i64::try_from(time.as_millis()).unwrap_or(i64::MAX);
            now.saturating_sub(ms)
        };
        Limits {
            delivered: before(self.delivered),
            failed: before(self.failed),
        }
    }
}

pub struct Cleaner {
    db: PathBuf,
    writer: Writer,
    keep: Keep,
    every: Duration,
}

impl Cleaner {
    pub fn new(db: PathBuf, writer: Writer, keep: Keep) -> Self {
        Self {
            db,
            writer,
            keep,
            every: EVERY,
        }
    }

    /// Cleans up right away and then regularly, until `stop` finishes.
    pub async fn run(self, stop: impl Future<Output = ()>) {
        let regularly = async {
            loop {
                let wait = match self.clean().await {
                    Ok(()) => self.every,
                    Err(error) => {
                        tracing::error!("can't delete old webhooks: {error:#}");
                        // For example, someone has to make room on a full disk first.
                        self.every / 60
                    }
                };
                sleep(wait).await;
            }
        };
        tokio::select! {
            () = stop => {}
            () = regularly => {}
        }
    }

    async fn clean(&self) -> Result<()> {
        let limits = self.keep.limits(now_ms());
        let path = self.db.clone();
        // With its own connection, a long search holds up nobody.
        let mut old = spawn_blocking(move || find(&path, limits)).await??;

        let mut deleted = 0;
        loop {
            // After every step, because SQLite needs much longer for each page if many
            // are free. And before the first one, in case the last run was interrupted.
            while self.step(shrink).await? {}
            if old.is_empty() {
                break;
            }
            let count;
            (old, count) = self.step(move |db| delete(db, old, limits)).await?;
            deleted += count;
        }
        if deleted > 0 {
            tracing::info!("deleted {deleted} old webhook(s)");
        }
        // So far, SQLite has only noted the new size in its log file.
        self.step(|db| db.query_row("PRAGMA wal_checkpoint", [], |_| Ok(())))
            .await
    }

    /// Leaves most of the time to the webhooks that arrive meanwhile.
    async fn step<T: Send + 'static>(
        &self,
        step: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        let started = Instant::now();
        let result = self.writer.run(step).await??;
        sleep(3 * started.elapsed()).await;
        Ok(result)
    }
}

/// The oldest one comes last.
fn find(path: &Path, limits: Limits) -> Result<Vec<i64>> {
    let db = db::open_to_read(path)?;
    let mut query = db.prepare(FIND)?;
    let mut old = Vec::new();
    for (state, limit) in [("delivered", limits.delivered), ("failed", limits.failed)] {
        for id in query.query_map((state, limit), |row| row.get(0))? {
            old.push(id?);
        }
    }
    Ok(old)
}

/// Deletes from the end. Returns what is left, and how many were deleted.
fn delete(
    db: &mut Connection,
    mut ids: Vec<i64>,
    limits: Limits,
) -> rusqlite::Result<(Vec<i64>, usize)> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let started = Instant::now();
    let mut deleted = 0;
    for _ in 0..STEP_SIZE {
        let Some(id) = ids.pop() else { break };
        deleted += tx
            .prepare_cached(DELETE)?
            .execute((id, limits.delivered, limits.failed))?;
        if started.elapsed() >= STEP_TIME {
            break;
        }
    }
    tx.commit()?;
    Ok((ids, deleted))
}

/// Makes the file smaller. Returns whether there may be more to do.
fn shrink(db: &mut Connection) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let started = Instant::now();
    let mut more = true;
    {
        let mut vacuum = tx.prepare("PRAGMA incremental_vacuum")?;
        let mut pages = vacuum.query([])?;
        // Each row stands for one page that was given back.
        for _ in 0..STEP_SIZE {
            more = pages.next()?.is_some();
            if !more || started.elapsed() >= STEP_TIME {
                break;
            }
        }
    }
    tx.commit()?;
    Ok(more)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        delivered: 900,
        failed: 500,
    };

    fn example() -> (tempfile::TempDir, PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let db = db::open(&path).unwrap();
        (dir, path, db)
    }

    /// Adds a webhook with these deliveries: kind, state, when it was finished, and
    /// the address of a test send.
    fn add(db: &Connection, deliveries: &[(&str, &str, Option<i64>, Option<&str>)]) -> i64 {
        db.execute(
            "INSERT INTO events (received_at, method, path, headers, body)
             VALUES (0, 'POST', '/', x'', x'')",
            [],
        )
        .unwrap();
        let id = db.last_insert_rowid();
        for (kind, state, finished_at, sent_to) in deliveries {
            db.execute(
                "INSERT INTO deliveries
                   (event_id, kind, state, next_attempt_at, finished_at, sent_to)
                 VALUES (?, ?, ?, 0, ?, ?)",
                (id, kind, state, finished_at, sent_to),
            )
            .unwrap();
            db.execute(
                "INSERT INTO attempts (delivery_id, started_at, duration_ms) VALUES (?, 0, 0)",
                [db.last_insert_rowid()],
            )
            .unwrap();
        }
        id
    }

    fn number(db: &Connection, sql: &str) -> i64 {
        db.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn exists(db: &Connection, id: i64) -> bool {
        number(db, &format!("SELECT count(*) FROM events WHERE id = {id}")) == 1
    }

    #[test]
    fn only_old_finished_webhooks_are_deleted() {
        let (_dir, path, mut db) = example();
        let test = Some("http://localhost:9999");
        let old = [
            add(&db, &[("auto", "delivered", Some(899), None)]),
            add(&db, &[("auto", "failed", Some(499), None)]),
            // Replayed long ago.
            add(
                &db,
                &[
                    ("auto", "failed", Some(100), None),
                    ("replay", "delivered", Some(899), None),
                ],
            ),
            // Test sends don't count.
            add(
                &db,
                &[
                    ("auto", "delivered", Some(100), None),
                    ("replay", "failed", Some(999), test),
                ],
            ),
        ];
        let kept = [
            add(&db, &[("auto", "delivered", Some(900), None)]),
            add(&db, &[("auto", "failed", Some(500), None)]),
            // Waiting, for the first time or again.
            add(&db, &[("auto", "pending", None, None)]),
            add(
                &db,
                &[
                    ("auto", "failed", Some(100), None),
                    ("replay", "pending", None, None),
                ],
            ),
            // This can't happen, but if it does, nothing is lost.
            add(
                &db,
                &[
                    ("auto", "pending", None, None),
                    ("replay", "delivered", Some(100), None),
                ],
            ),
            // Replayed not long ago.
            add(
                &db,
                &[
                    ("auto", "delivered", Some(100), None),
                    ("replay", "failed", Some(600), None),
                ],
            ),
            add(
                &db,
                &[
                    ("auto", "failed", Some(600), None),
                    ("replay", "delivered", Some(100), test),
                ],
            ),
        ];

        // Even if it is asked to delete all of them.
        let all = (0..=20).collect();
        let (left, deleted) = delete(&mut db, all, LIMITS).unwrap();
        assert_eq!((left, deleted), (vec![], old.len()));
        for id in old {
            assert!(!exists(&db, id), "{id} is old");
        }
        for id in kept {
            assert!(exists(&db, id), "{id} is kept");
        }
        // Nothing of the old ones is left.
        assert_eq!(number(&db, "SELECT count(*) FROM deliveries"), 11);
        assert_eq!(number(&db, "SELECT count(*) FROM attempts"), 11);

        let candidates = find(&path, LIMITS).unwrap();
        assert!(!candidates.contains(&kept[0]) && !candidates.contains(&kept[1]));
    }

    #[test]
    fn finds_all_old_ones_through_an_index_the_oldest_last() {
        let (_dir, path, db) = example();
        for (state, finished_at) in [
            ("delivered", 300),
            ("delivered", 899),
            ("delivered", 100),
            ("delivered", 900),
            ("failed", 499),
            ("failed", 500),
        ] {
            add(&db, &[("auto", state, Some(finished_at), None)]);
        }
        assert_eq!(find(&path, LIMITS).unwrap(), [2, 1, 3, 5]);

        for sql in [FIND, DELETE] {
            let mut query = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let values = vec![1; query.parameter_count()];
            let plan: Vec<String> = query
                .query_map(rusqlite::params_from_iter(values), |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let plan = plan.join("\n");
            assert!(!plan.contains("SCAN"), "{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
    }

    #[test]
    fn work_is_split_into_short_steps_and_the_file_gets_smaller() {
        let (_dir, _path, mut db) = example();
        db.execute_batch(
            "BEGIN;
             INSERT INTO events (received_at, method, path, headers, body)
               WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
               SELECT 0, 'POST', '/', x'', zeroblob(5000) FROM n;
             INSERT INTO deliveries (event_id, kind, state, next_attempt_at, finished_at)
               SELECT id, 'auto', 'delivered', 0, 100 FROM events;
             COMMIT;",
        )
        .unwrap();
        let before = number(&db, "PRAGMA page_count");

        let mut left: Vec<i64> = (1..=20_000).collect();
        let (mut steps, mut total) = (0, 0);
        while !left.is_empty() {
            let before = left.len();
            let deleted;
            (left, deleted) = delete(&mut db, left, LIMITS).unwrap();
            assert_eq!(before - left.len(), deleted);
            assert!(deleted <= 100);
            steps += 1;
            total += deleted;
        }
        assert_eq!(total, 20_000);
        assert!(steps >= 200);

        let mut size = before;
        loop {
            let more = shrink(&mut db).unwrap();
            let smaller = number(&db, "PRAGMA page_count");
            assert!(size - smaller <= 100 + 1, "{size} to {smaller} pages");
            size = smaller;
            if !more {
                break;
            }
        }
        assert_eq!(number(&db, "PRAGMA freelist_count"), 0);
        let after = number(&db, "PRAGMA page_count");
        assert!(after < before / 100, "{before} pages before, {after} after");
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)),
            Ok("ok".into())
        );
    }

    #[test]
    fn a_step_ends_early_if_the_disk_is_slow() {
        let (_dir, _path, mut db) = example();
        db.execute_batch("BEGIN").unwrap();
        let ids: Vec<i64> = (0..100)
            .map(|_| add(&db, &[("auto", "delivered", Some(1), None)]))
            .collect();
        db.execute_batch("COMMIT").unwrap();
        // Counting to a million takes a few milliseconds.
        db.execute_batch(
            "CREATE TRIGGER slow BEFORE DELETE ON events
             BEGIN SELECT count(*) FROM events a, events b, events c; END",
        )
        .unwrap();

        let (left, deleted) = delete(&mut db, ids, LIMITS).unwrap();
        assert!((1..50).contains(&deleted), "{deleted} in one step");
        assert_eq!(left.len(), 100 - deleted);
    }

    #[tokio::test]
    async fn cleans_up_at_once_and_then_regularly_until_it_is_stopped() {
        let (_dir, path, db) = example();
        let (writer, thread) = Writer::start(db::open(&path).unwrap());
        let hours = |n: i64| Some(now_ms() - n * 60 * 60 * 1000);
        let cleaner = Cleaner {
            every: Duration::from_millis(5),
            ..Cleaner::new(
                path,
                writer,
                Keep {
                    delivered: Duration::from_secs(2 * 60 * 60),
                    failed: Duration::from_secs(4 * 60 * 60),
                },
            )
        };
        let kept = [
            add(&db, &[("auto", "delivered", hours(1), None)]),
            add(&db, &[("auto", "failed", hours(3), None)]),
        ];
        let first = add(&db, &[("auto", "delivered", hours(3), None)]);

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let running = tokio::spawn(cleaner.run(async { _ = stopped.await }));
        let gone = async |id| {
            while exists(&db, id) {
                sleep(Duration::from_millis(1)).await;
            }
        };
        let both = async {
            gone(first).await;
            gone(add(&db, &[("auto", "failed", hours(5), None)])).await;
        };
        tokio::time::timeout(Duration::from_secs(20), both)
            .await
            .expect("both are deleted");
        for id in kept {
            assert!(exists(&db, id));
        }

        stop.send(()).unwrap();
        running.await.unwrap();
        // It ends only if nobody can write any more.
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn after_an_error_it_tries_again_soon() {
        let (_dir, path, db) = example();
        let (writer, _thread) = Writer::start(db::open(&path).unwrap());
        let keep = Keep {
            delivered: Duration::from_millis(1),
            failed: Duration::from_millis(1),
        };
        let id = add(&db, &[("auto", "delivered", Some(1), None)]);
        db.execute_batch(
            "CREATE TRIGGER broken BEFORE DELETE ON events
             BEGIN SELECT RAISE(ABORT, 'no room'); END",
        )
        .unwrap();

        // An hour would be too long for this test, a minute isn't.
        let cleaner = Cleaner {
            every: Duration::from_secs(60),
            ..Cleaner::new(path, writer, keep)
        };
        let running = tokio::spawn(cleaner.run(std::future::pending()));
        sleep(Duration::from_millis(200)).await;
        assert!(exists(&db, id));
        db.execute_batch("DROP TRIGGER broken").unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while exists(&db, id) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("it is deleted at the next try");
        running.abort();
    }

    #[test]
    fn a_very_long_time_means_forever() {
        let keep = Keep {
            delivered: Duration::from_secs(u64::MAX),
            failed: Duration::from_millis(400),
        };
        let limits = keep.limits(1000);
        assert!(limits.delivered < 0);
        assert_eq!(limits.failed, 600);
    }
}
