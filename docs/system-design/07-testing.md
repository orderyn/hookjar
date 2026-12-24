# 07 Testing

The promise is "we never lose a webhook we accepted". Most of the testing effort
goes there.

## Crash tests

A test sender posts numbered webhooks and writes down every ID that got a `200`. A
test app writes down every ID it receives. We kill processes at random moments and
restart them. At the end:

> Every ID that got a `200` was received by the app, or is stored as `pending` or
> `failed`.

Duplicates are allowed and counted.

| Test | How |
|---|---|
| hookjar dies while receiving | `kill -9` during steady traffic, many rounds |
| hookjar dies while delivering | `kill -9` while the app is slow to reply |
| App dies and returns | Stop it, send webhooks, start it. All arrive, and no attempts were used up |
| Disk full | The database may not grow. Senders get `503`, and the app isn't sent the same webhook repeatedly |

The first two are in `tests/crash.rs`: eight senders post as fast as they can while hookjar
is killed again and again. Each runs 10 rounds by default. For a longer run:

```bash
HOOKJAR_CRASH_ROUNDS=60 cargo test --test crash -- --nocapture
```

**What this cannot prove:** `kill -9` stops the program, not the machine. Surviving
a power cut depends on `synchronous = FULL` and on the disk being honest about
syncing. We check that the setting is on, and say this plainly in the user guide.

## Behaviour tests

These run against a test app that can be told how to reply.

- **Unchanged request:** binary bodies, empty bodies, repeated headers, compressed
  bodies and odd query strings arrive as sent
- **Retry:** 500, 404, redirect, timeout and dropped connection each use an attempt
- **Pause:** a refused connection uses no attempt, and one bad webhook doesn't block
  the others
- **Give up:** the last attempt leads to `failed`
- **Paths:** each URL example in [02](02-architecture.md) and each attack in
  [06](06-security.md)
- **Broken upload:** a body that ends early is not saved and gets no `200`
- **Slots:** never more than the limit, a free slot is refilled at once, and no webhook
  is sent twice at the same time
- **Priority:** an important webhook gets the next free slot, and normal ones still move
- **Loops:** forwarding to itself, or to another hookjar that forwards back, ends with
  one `508`
- **Locking:** a second server on the same file refuses to start
- **Replay:** a failed webhook arrives after the app is fixed, one that is still being
  retried isn't sent twice, and a test send never changes a webhook's state
- **Cleanup:** old webhooks are deleted and the file gets smaller, but one that is still
  waiting is never deleted, even if it was replayed after a long time

Tests wait milliseconds where the real schedule waits seconds or hours. That schedule is
checked too, but without waiting for it.

## Works with a real framework

The [example apps](../../examples/README.md) in Spring Boot and Node check signatures and
skip duplicates. They are tests and documentation at the same time. The same test runs
both of them behind hookjar:

- webhooks that arrive while the app is down or has the wrong secret are not lost
- the app does its work once, although a webhook is sent twice or replayed
- signatures stay valid for binary bodies, forms and bodies of 3 MB
- after `kill -9` of the app and hookjar, while many webhooks are delivered, the app has
  still handled each of them exactly once

## Works behind Caddy

Run both setups from [09 Deployment](09-deployment.md) with a real Caddy. Stop the first
hookjar in two ways: kill it, so connections are refused, and block its port, so they
hang. In both cases new webhooks must get a `200` from the second, with their whole body,
and without waiting for a health check. This must also work right after another webhook,
because Caddy may still have a connection open.

Also restart hookjar while many senders send. For each webhook, compare the body with the
path: an old Caddy sent [the body of another one](09-deployment.md#which-caddy).

This is done by hand, before a release and when the Caddyfiles change.

## Every download works

Before a version is published, all tests run on the optimized build for each system. Then each
download is unpacked on its own system and has to receive and deliver a webhook, on Linux also
in containers with old and new systems. If one of them fails, nothing is published.

The Linux downloads are built on AlmaLinux 8, because a program that is built on an old Linux
also runs on newer ones. We tried a build that runs on every Linux, with musl, but it was only
half as fast.

## Benchmark

Measure on a normal laptop or server disk, and publish the machine details with the
numbers:

- time to reply at 100 webhooks per second (50%, 99%, slowest)
- most webhooks per second before replies slow down
- time to deliver 10,000 waiting webhooks after the app returns

## On every push

Formatting (`cargo fmt`), lints (`clippy`), and all tests, including the example apps and
the short crash tests. The long ones are run by hand for now.
