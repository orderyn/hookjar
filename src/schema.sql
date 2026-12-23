-- Explained in docs/system-design/03-storage.md. All times are Unix time in ms.

CREATE TABLE events (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  received_at INTEGER NOT NULL,
  method      TEXT    NOT NULL,
  path        TEXT    NOT NULL,
  headers     BLOB    NOT NULL,
  body        BLOB    NOT NULL
) STRICT;

CREATE TABLE deliveries (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id        INTEGER NOT NULL REFERENCES events(id) ON DELETE CASCADE,
  kind            TEXT    NOT NULL CHECK (kind IN ('auto', 'replay')),
  priority        INTEGER NOT NULL DEFAULT 0 CHECK (priority IN (0, 1)),
  sent_to         TEXT,
  state           TEXT    NOT NULL DEFAULT 'pending'
                  CHECK (state IN ('pending', 'delivered', 'failed')),
  attempts        INTEGER NOT NULL DEFAULT 0,
  next_attempt_at INTEGER NOT NULL,
  finished_at     INTEGER
) STRICT;

CREATE INDEX deliveries_due   ON deliveries(priority, next_attempt_at, id) WHERE state = 'pending';
CREATE INDEX deliveries_event ON deliveries(event_id);
CREATE INDEX deliveries_done  ON deliveries(state, finished_at) WHERE state <> 'pending';

CREATE TABLE attempts (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  delivery_id   INTEGER NOT NULL REFERENCES deliveries(id) ON DELETE CASCADE,
  started_at    INTEGER NOT NULL,
  duration_ms   INTEGER NOT NULL,
  status_code   INTEGER,
  error         TEXT,
  response_body BLOB
) STRICT;

CREATE INDEX attempts_delivery ON attempts(delivery_id);

CREATE TABLE targets (
  origin     TEXT PRIMARY KEY,
  down_since INTEGER NOT NULL,
  last_error TEXT    NOT NULL
) STRICT;

-- Filled and emptied again by the health check after a save has failed.
CREATE TABLE space_check (
  filler BLOB NOT NULL
) STRICT;
