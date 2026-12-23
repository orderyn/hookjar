//! What the sending side reads from the database.

use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{Connection, Row};

/// One connection is enough, because each read takes well under a millisecond.
#[derive(Clone)]
pub struct Reader {
    db: Arc<Mutex<Connection>>,
}

/// A delivery that should be sent now.
#[derive(Clone, Debug, PartialEq)]
pub struct Due {
    pub delivery_id: i64,
    pub event_id: i64,
    pub important: bool,
    /// How often it has been tried already.
    pub tries: u32,
    pub body_size: u32,
}

#[derive(Debug, Default)]
pub struct Waiting {
    /// The one that has been due the longest comes first.
    pub important: Vec<Due>,
    pub normal: Vec<Due>,
    /// When the next one will be due.
    pub next_at: Option<i64>,
}

pub struct Event {
    pub method: String,
    pub path: String,
    pub headers: Vec<u8>,
    pub body: Vec<u8>,
}

const DUE: &str = "SELECT d.id, d.event_id, d.priority, d.attempts, length(e.body)
     FROM deliveries d JOIN events e ON e.id = d.event_id
     WHERE d.state = 'pending' AND d.priority = ? AND d.next_attempt_at <= ?
     ORDER BY d.next_attempt_at, d.id
     LIMIT ?";
const NEXT: &str = "SELECT min(next_attempt_at) FROM deliveries
     WHERE state = 'pending' AND priority = ? AND next_attempt_at > ?";

impl Reader {
    pub fn new(db: Connection) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
        }
    }

    /// Finds up to `limit` important and `limit` normal deliveries.
    pub async fn waiting(&self, now: i64, limit: usize) -> anyhow::Result<Waiting> {
        self.read(move |db| {
            let due = |priority: i64| {
                db.prepare_cached(DUE)?
                    .query_map((priority, now, limit as i64), read_due)?
                    .collect::<rusqlite::Result<Vec<_>>>()
            };
            let next = |priority: i64| {
                db.prepare_cached(NEXT)?
                    .query_row((priority, now), |row| row.get::<_, Option<i64>>(0))
            };
            Ok(Waiting {
                important: due(1)?,
                normal: due(0)?,
                next_at: [next(1)?, next(0)?].into_iter().flatten().min(),
            })
        })
        .await
    }

    pub async fn event(&self, id: i64) -> anyhow::Result<Event> {
        self.read(move |db| read_event(db, id)).await
    }

    async fn read<T: Send + 'static>(
        &self,
        query: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let db = self.db.clone();
        // Usually quick, but after a restart the disk may have to be read.
        let read = move || query(&db.lock().unwrap_or_else(PoisonError::into_inner));
        Ok(tokio::task::spawn_blocking(read).await??)
    }
}

pub fn read_event(db: &Connection, id: i64) -> rusqlite::Result<Event> {
    db.prepare_cached("SELECT method, path, headers, body FROM events WHERE id = ?")?
        .query_row([id], |row| {
            Ok(Event {
                method: row.get(0)?,
                path: row.get(1)?,
                headers: row.get(2)?,
                body: row.get(3)?,
            })
        })
}

fn read_due(row: &Row) -> rusqlite::Result<Due> {
    Ok(Due {
        delivery_id: row.get(0)?,
        event_id: row.get(1)?,
        important: row.get(2)?,
        tries: row.get(3)?,
        body_size: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn example() -> (tempfile::TempDir, Connection, Reader) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let db = db::open(&path).unwrap();
        db.execute_batch(
            "INSERT INTO events (id, received_at, method, path, headers, body) VALUES
               (1, 0, 'POST', '/a?x=1', x'613a20310d0a', x'00ff');
             INSERT INTO deliveries (id, event_id, kind, priority, state, attempts, next_attempt_at)
             VALUES
               (1, 1, 'auto', 0, 'pending',   3, 200),
               (2, 1, 'auto', 0, 'pending',   0, 100),
               (3, 1, 'auto', 0, 'pending',   0, 100),
               (4, 1, 'auto', 1, 'pending',   0, 300),
               (5, 1, 'auto', 0, 'delivered', 1, 0),
               (6, 1, 'auto', 1, 'failed',    1, 0),
               (7, 1, 'auto', 0, 'pending',   1, 900),
               (8, 1, 'auto', 1, 'pending',   1, 800);",
        )
        .unwrap();
        let reader = Reader::new(db::open_to_read(&path).unwrap());
        (dir, db, reader)
    }

    fn ids(due: &[Due]) -> Vec<i64> {
        due.iter().map(|due| due.delivery_id).collect()
    }

    #[tokio::test]
    async fn finds_what_is_due_oldest_first() {
        let (_dir, _db, reader) = example();

        let waiting = reader.waiting(300, 10).await.unwrap();
        assert_eq!(ids(&waiting.important), [4]);
        assert_eq!(ids(&waiting.normal), [2, 3, 1]);
        assert_eq!(waiting.next_at, Some(800));
        assert_eq!(
            waiting.normal[2],
            Due {
                delivery_id: 1,
                event_id: 1,
                important: false,
                tries: 3,
                body_size: 2
            }
        );

        let waiting = reader.waiting(300, 2).await.unwrap();
        assert_eq!(ids(&waiting.normal), [2, 3]);

        let waiting = reader.waiting(900, 10).await.unwrap();
        assert_eq!(ids(&waiting.important), [4, 8]);
        assert_eq!(waiting.next_at, None);
    }

    #[tokio::test]
    async fn reads_an_event() {
        let (_dir, _db, reader) = example();

        let event = reader.event(1).await.unwrap();
        assert_eq!((&*event.method, &*event.path), ("POST", "/a?x=1"));
        assert_eq!(event.headers, b"a: 1\r\n");
        assert_eq!(event.body, [0x00, 0xff]);

        assert!(reader.event(2).await.is_err());
    }

    #[test]
    fn a_long_queue_is_not_searched() {
        let (_dir, db, _reader) = example();
        for sql in [DUE, NEXT] {
            let sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut query = db.prepare(&sql).unwrap();
            let values = vec![1; query.parameter_count()];
            let plan: Vec<String> = query
                .query_map(rusqlite::params_from_iter(values), |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let plan = plan.join("\n");
            assert!(plan.contains("deliveries_due (priority=? AND"), "{plan}");
            assert!(!plan.contains("SCAN"), "{plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        }
    }
}
