# 08 Decisions

Each entry says what we chose, why, and what it costs us.

## 1. Reply after saving, before delivering

**Why:** the sender is never kept waiting by a slow or dead app.
**Cost:** the sender can't see your app's reply, so
[verification handshakes](01-requirements.md#known-limitation-verification-handshakes)
don't work.

## 2. At-least-once delivery

**Why:** if we crash after the app replied but before recording it, we can't know
whether the app finished. Sending again is safe if the app skips duplicates. Not
sending could lose the webhook.
**Cost:** the app must skip duplicates.

## 3. SQLite for storage

| Option | Why not |
|---|---|
| Postgres or Redis | One more server to install and keep running |
| RabbitMQ, NATS or Kafka | The same, and harder to search by ID or replay a single message |
| Our own log file | We would have to get crash safety, search and cleanup right ourselves |

**Why SQLite:** one file, proven crash safety, and it can answer questions such as
"which webhooks failed?".
**Cost:** one machine only.

## 4. Pause when the app is unreachable

**Why:** an outage shouldn't use up attempts, and waiting webhooks should go out
seconds after the app returns, not when their next retry happens to be due.
**Cost:** a little more logic than plain retries.

## 5. The CLI talks to the database, not to the server

**Why:** `list` and `show` work even when the server is down, which is when you need
them. There is also no admin API to protect.
**Cost:** a replay can take up to a second to start.

## 6. Rust

**Why:** a single binary with low memory use and no runtime to install. It is also a
project goal to build this in Rust.
**Cost:** slower to write than some languages. Rust alone doesn't make it fast: the
disk sync is likely to be the slowest step.

## Open questions

| # | Question | Suggestion |
|---|---|---|
| 1 | Which license? | MIT |
| 2 | Support Meta and Slack handshakes? | After the first version. For Meta, an option to pass `GET` requests straight to the app. For Slack, answer the challenge in hookjar |
| 3 | Tell someone when a webhook fails for good? | After the first version. Until then, scripts can use `hookjar list --failed --json` |
| 4 | Several apps behind one hookjar? | After the first version. Until then, run one hookjar per app, each with its own `--db` and `--port` |
| 5 | Treat `502` and `504` as "app unreachable"? | Decide after trying it behind nginx |
