# 04 Delivery

## States

```mermaid
stateDiagram-v2
    [*] --> pending: saved, or replayed
    pending --> pending: attempt failed, try later
    pending --> delivered: app replied 2xx
    pending --> failed: out of attempts
    delivered --> [*]
    failed --> [*]
```

There is no "sending" state on disk. A webhook stays `pending` until we have a
result, so after a crash there is nothing to repair: it is simply still pending.

Replaying never changes an old delivery. It adds a new one for the same event.

## Two kinds of failure

They need different handling.

| | App unreachable | App answered badly |
|---|---|---|
| **Examples** | Connection refused, host not found, no connection within 5 s | Any reply that isn't 2xx, no reply within 30 s, connection dropped midway |
| **Meaning** | The app is down. It never saw the webhook | Something went wrong with this webhook |
| **Action** | Pause **all** deliveries to that app | Retry **this** webhook later |
| **Uses up an attempt?** | No | Yes |

If an outage used up attempts, a long weekend would turn every waiting webhook
into a failure, although nothing was wrong with any of them.

A timeout or a dropped connection counts against the one webhook on purpose. If a
single webhook crashes or hangs your app, the others must still get through.

## App unreachable: pause and probe

1. The first connection failure marks the app as down. Deliveries stop.
2. hookjar tries one waiting webhook after 1, 2, 4 and 8 seconds, then every 15.
3. As soon as a connection works, whatever the reply, the app is up again.
   Everything that is due goes out, oldest first, 10 at a time.

There is no time limit. If the app is down for a week, its webhooks wait a week.

**Behind a proxy**, such as nginx, a dead app often looks like a `502` reply, not a
connection failure. Those webhooks follow the retry schedule below. Point
`--forward` straight at the app where you can.

## App answered badly: retry schedule

The delay starts at 2 seconds and doubles up to 1 hour, with 20 attempts in total:

```
2s 4s 8s 16s 32s 1m 2m 4m 8m 17m 34m, then every hour
```

That is about 9 hours. After the last attempt the delivery becomes `failed`. The
webhook is still stored, and `hookjar replay --failed` sends all of them again once
you've fixed the bug.

- Each delay is changed randomly by up to 20%, so webhooks that failed together
  don't all return together.
- `4xx` replies are retried too. A `404` or `401` is often a deploy or
  configuration mistake that you will fix.
- Redirects count as failures and are not followed, because following one can turn
  a `POST` into a `GET` without its body.

## What happens after a crash

| hookjar dies... | Result |
|---|---|
| Before the save finishes | No `200` was sent. The sender sees a failure |
| After saving, before replying | The sender sees a failure and may resend. **Possible duplicate** |
| After replying, before delivering | Delivered after restart |
| While the app is handling it | Delivered again after restart. **Possible duplicate** |
| After the app replied, before we record it | Delivered again after restart. **Possible duplicate** |

No row loses a webhook we accepted. The cost is duplicates.

## Duplicates: what the app must do

Use the **sender's** event ID, such as GitHub's `X-GitHub-Delivery` header or the
`id` in a Stripe event. Save it with a unique constraint, in the same transaction
as the work. If it already exists, reply `200` and do nothing.

Don't use `Hookjar-Event-Id` for this. If the sender resends an event, hookjar
stores it as a new one with a new ID.

## If a result can't be saved

Suppose the app accepts a webhook but the disk is full, so we can't record it.
hookjar keeps the result in memory and tries to save it again. Until that works, the
webhook keeps its place among the 10 running deliveries and is not sent again. In
the worst case deliveries stop, instead of your app getting the same webhook over
and over.

## How work is found

The Dispatcher wakes when a webhook arrives, when a retry is due, and at least once
a second. The last one is how it notices a replay added by the CLI, which is a
separate process.
