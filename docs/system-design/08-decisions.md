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

`replay --to` is the exception. The command sends the webhook itself, so a broken test
address can never hold up real deliveries.

## 6. Rust

**Why:** a single binary with low memory use and no runtime to install. It is also a
project goal to build this in Rust.
**Cost:** slower to write than some languages. Rust alone doesn't make it fast: the
disk sync is likely to be the slowest step.

## 7. Priority changes the order, not the safety

We considered two lanes: save before replying for important webhooks, and reply first,
then save in batches of 50, for the rest.

**Why not:** a crash would lose up to 50 webhooks that the sender believes were
delivered, with no trace. The gain is only a few milliseconds, because saves are already
[grouped](03-storage.md#grouped-commits). With one way of saving, forgetting to mark a
payment path makes it later, not lost.
**Cost:** every webhook waits for a disk sync before its `200`.

## 8. No queue in memory

We considered loading all waiting webhooks into memory and sending from there.

**Why not:** [reading from SQLite](03-storage.md#reading-is-cheap) takes a fraction of a
millisecond, while sending takes many. A memory queue would need over 2 GB for 1 million
webhooks, would have to be loaded after each restart, and would not see replays added by
the CLI.
**Cost:** one more small read for every send. We would look at this again if the database
moved to another machine.

## 9. Save first, even when the app is up

We considered sending first and saving only when the app fails.

**Why not:** the sender would wait for the app again, and GitHub gives up after 10
seconds. A burst would hit the app directly, and there would be nothing to look at or
replay after a success.
**Cost:** every webhook is written to disk.

## 10. Caddy or nginx for balancing, not our own

**Why:** they already do load balancing, health checks and HTTPS.
**Cost:** one more program to run if you want a backup hookjar.

## Open questions

| # | Question | Suggestion |
|---|---|---|
| 1 | Which license? | Decided: MIT |
| 2 | Support Meta and Slack handshakes? | After the first version. For Meta, an option to pass `GET` requests straight to the app. For Slack, answer the challenge in hookjar |
| 3 | Tell someone when a webhook fails for good? | After the first version. Until then, scripts can use `hookjar list --failed --json` |
| 4 | Several apps behind one hookjar? | After the first version. Until then, run one hookjar per app, each with its own `--db` and `--port` |
| 5 | Treat `502` and `504` as "app unreachable"? | Decide after trying it behind nginx |
| 6 | A "reply before saving" option for data you can afford to lose? | Only if the benchmark shows that saving is too slow. It would be chosen per path, and safe saving would stay the default |
| 7 | Let several hookjars share one queue? | Not planned. It needs a shared database such as Postgres, and at that size an existing tool such as Convoy may fit better |
