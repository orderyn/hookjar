# 03 Storage

Everything lives in one SQLite file.

## Tables

```mermaid
erDiagram
    events ||--|{ deliveries : "is delivered by"
    deliveries ||--o{ attempts : "is tried in"
    targets {
        text origin PK
    }
```

- **events**: what the sender sent. Never changed after saving.
- **deliveries**: the job of getting one event to the app. Receiving creates one,
  and each replay adds another, so the history is kept.
- **attempts**: each HTTP call to the app and its result.
- **targets**: apps that cannot be reached right now, so `status` can show them.

```sql
CREATE TABLE events (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  received_at INTEGER NOT NULL,             -- Unix time in ms, like all times here
  method      TEXT    NOT NULL,
  path        TEXT    NOT NULL,             -- includes the query string
  headers     BLOB    NOT NULL,             -- "name: value" lines, in order
  body        BLOB    NOT NULL              -- exact bytes
) STRICT;

CREATE TABLE deliveries (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id        INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
  kind            TEXT    NOT NULL CHECK (kind IN ('auto', 'replay')),
  target_override TEXT,                     -- only set by replay --to
  state           TEXT    NOT NULL DEFAULT 'pending'
                  CHECK (state IN ('pending', 'delivered', 'failed')),
  attempts        INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL,
  finished_at     INTEGER                   -- set when delivered or failed
) STRICT;

CREATE INDEX deliveries_due   ON deliveries(next_attempt_at, id) WHERE state = 'pending';
CREATE INDEX deliveries_event ON deliveries(event_id);
CREATE INDEX deliveries_done  ON deliveries(state, finished_at) WHERE state <> 'pending';

CREATE TABLE attempts (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  delivery_id   INTEGER NOT NULL REFERENCES deliveries(id) ON DELETE CASCADE,
  started_at    INTEGER NOT NULL,
  duration_ms   INTEGER NOT NULL,
  status_code   INTEGER,                    -- empty if there was no HTTP reply
  error         TEXT,                       -- e.g. "timed out after 30s"
  response_body BLOB                        -- first 4 KiB only
) STRICT;

CREATE INDEX attempts_delivery ON attempts(delivery_id);

CREATE TABLE targets (
  origin     TEXT PRIMARY KEY,              -- e.g. "http://localhost:8080"
  down_since INTEGER NOT NULL,
  last_error TEXT    NOT NULL
) STRICT;
```

The event and its first delivery are saved in the same transaction, so there is
never a stored event that nobody will deliver.

The app's address is not stored with each delivery. Waiting webhooks follow the
current `--forward`, so moving your app to another port doesn't strand them.

`PRAGMA user_version` records the schema version, for upgrades later.

## When is a webhook safe?

After a commit has been synced to disk. These settings make that true:

| Setting | Why |
|---|---|
| `journal_mode = WAL` | The CLI can read while the server writes |
| `synchronous = FULL` | [Syncs on every commit][wal]. With `NORMAL`, a power cut could lose webhooks we already answered with `200` |
| `fullfsync = ON` | On macOS a normal sync can stop at the drive's own cache |
| `foreign_keys = ON` | Deleting an event also deletes its deliveries and attempts |
| `busy_timeout = 5000` | The server and CLI wait for each other instead of failing |
| `auto_vacuum = INCREMENTAL` | Disk space can be given back after cleanup |

We set these ourselves instead of trusting defaults, which vary between builds.

## Grouped commits

Syncing is the slow part, so the Writer takes everything waiting (up to 64
webhooks) and saves it in one commit. Each sender gets its reply only after the
commit that holds its webhook. With no other traffic a webhook is saved
immediately, so nobody waits for a group to fill.

A quick Python test of this schema with 2 KiB bodies, on one cloud machine:

| Webhooks per commit | Saved per second |
|---|---|
| 1 | about 6,000 |
| 32 | about 35,000 |

Real disks can be much slower to sync, so read this as "grouping helps", not as a
speed promise. [07 Testing](07-testing.md) covers the real benchmark.

## Where the file lives

- By default, in the user's data folder. `--db` changes it.
- It must be on a **local disk**. SQLite's WAL mode [does not work over a network
  filesystem][wal].
- The server holds a lock file next to the database. A second server on the same
  file refuses to start, because both would deliver the same webhooks.

## Cleanup

| State | Kept for |
|---|---|
| `delivered` | 7 days (`--keep`) |
| `failed` | 30 days (`--keep-failed`) |
| `pending` | Never deleted automatically |

An event is deleted only when none of its deliveries is pending and the newest one
is past its limit. Cleanup runs hourly in small batches so it doesn't hold up new
webhooks.

[wal]: https://www.sqlite.org/wal.html
