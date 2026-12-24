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
- **targets**: the app, if it cannot be reached right now, so `status` can show it.
  Cleared when the server starts or stops.
- **space_check**: lets the [health check](05-cli.md#health-check) find out whether a full
  disk has room again.

```sql
CREATE TABLE events (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  received_at INTEGER NOT NULL,             -- Unix time in ms, like all times here
  method      TEXT    NOT NULL,
  path        TEXT    NOT NULL,             -- includes the query string
  headers     BLOB    NOT NULL,             -- "name: value" lines. Repeated names keep their order
  body        BLOB    NOT NULL              -- exact bytes
) STRICT;

CREATE TABLE deliveries (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id        INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
  kind            TEXT    NOT NULL CHECK (kind IN ('auto', 'replay')),
  priority        INTEGER NOT NULL DEFAULT 0 CHECK (priority IN (0, 1)), -- 1 = important
  sent_to         TEXT,                     -- only set by replay --to
  state           TEXT    NOT NULL DEFAULT 'pending'
                  CHECK (state IN ('pending', 'delivered', 'failed')),
  attempts        INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL,
  finished_at     INTEGER                   -- set when delivered or failed
) STRICT;

CREATE INDEX deliveries_due   ON deliveries(priority, next_attempt_at, id) WHERE state = 'pending';
CREATE INDEX deliveries_event ON deliveries(event_id);
CREATE INDEX deliveries_done  ON deliveries(state, finished_at) WHERE state <> 'pending';

CREATE TABLE attempts (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  delivery_id   INTEGER NOT NULL REFERENCES deliveries(id) ON DELETE CASCADE,
  started_at    INTEGER NOT NULL,
  duration_ms   INTEGER NOT NULL,
  status_code   INTEGER,                    -- empty if there was no HTTP reply
  error         TEXT,                       -- e.g. "no reply within 30s"
  response_body BLOB                        -- first 4 KiB only
) STRICT;

CREATE INDEX attempts_delivery ON attempts(delivery_id);

CREATE TABLE targets (
  origin     TEXT PRIMARY KEY,              -- e.g. "http://localhost:8080"
  down_since INTEGER NOT NULL,
  last_error TEXT    NOT NULL
) STRICT;

CREATE TABLE space_check (
  filler BLOB NOT NULL                      -- used by the health check, normally empty
) STRICT;
```

The event and its first delivery are saved in the same transaction, so there is
never a stored event that nobody will deliver.

The app's address is not stored with each delivery. Waiting webhooks follow the
current `--forward`, so moving your app to another port doesn't strand them.

The priority is decided once, when the webhook arrives. A replay copies it.

An event's state is the state of its newest delivery. Test sends with
`replay --to` are kept in the history but don't count.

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

Results of deliveries go into the same commits. If a commit fails, for example because
the disk is nearly full, webhooks and results are saved separately. That way, a large
webhook that doesn't fit can't hold up a small result.

A quick Python test of this schema with 2 KiB bodies, on one cloud machine:

| Webhooks per commit | Saved per second |
|---|---|
| 1 | about 6,000 |
| 32 | about 36,000 |
| 64 | about 39,000 |

This measures storage only, not receiving over HTTP, and other disks can be much
slower to sync. Read it as "grouping helps", not as a speed promise.
[07 Testing](07-testing.md) covers the real benchmark.

## Very large bursts

In the same test, 1 million webhooks took 26 seconds to save and used 4.2 GB.

| 1 million webhooks in... | Per second | Result |
|---|---|---|
| A day | 12 | Easy |
| An hour | 278 | Easy |
| A minute | 16,667 | Possible on a fast disk |
| One second | 1,000,000 | Most get `503` |

A webhook that can't be saved within 5 seconds gets a `503`. hookjar never claims to
have saved something it didn't.

Sending is the slower side. An app that needs 50 ms per webhook, 10 at a time,
handles 200 per second, so 1 million take about 83 minutes. That is why
[priority](04-delivery.md#priority) matters.

## Reading is cheap

With 1 million webhooks waiting, finding the next ones to send, with their bodies,
took about 0.07 ms. After reopening the file, the first ones were ready in about
1 ms. The file was already in the system's memory cache, so the first reads after a
reboot will be slower.

This is why there is no queue in memory. See
[08 Decisions](08-decisions.md#8-no-queue-in-memory).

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

The time starts when the webhook was delivered or failed for good. An event is deleted
only when none of its deliveries is pending and the newest one is past its limit. A
replay therefore starts the time again. Test sends don't count.

Cleanup runs when hookjar starts, and then every hour. Nothing can be saved while
something is deleted, so it works in steps of up to 100 webhooks and about 10 ms, and
pauses in between. In a test, deleting 300,000 webhooks (1.2 GB) took one minute. During
that time, 99% of the new webhooks were answered within 8 ms, and all within 30 ms.

After each step, the free space goes back to the system, so the file gets smaller.

**If the disk is completely full,** SQLite can't delete anything either, because that needs
a little room first. New webhooks get a `503` then. Free a few megabytes, and hookjar
continues without a restart. It tries to clean up again every minute until that works.

[wal]: https://www.sqlite.org/wal.html
