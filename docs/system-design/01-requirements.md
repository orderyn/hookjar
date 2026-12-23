# 01 Requirements

## Problem

An outside service calls your app's webhook URL. If your app is down, restarting
or broken at that moment, you can miss the event. What happens next depends on
the sender:

- **GitHub** waits 10 seconds for a reply and [does not automatically redeliver][gh-fail]
  failed deliveries.
- **Stripe** [retries for up to three days][stripe] in live mode.
- Many smaller services send once and never again.

So you may have to notice the gap yourself, find what was missed and recover it
by hand.

## Who it is for

1. **A developer on a laptop** who wants to restart their app freely and replay
   a webhook without triggering it again.
2. **A small team with one server** that wants missed webhooks to be retried
   without running a message broker.

## Must do (first version)

| # | Requirement |
|---|---|
| R1 | Save a webhook to disk before replying `200` |
| R2 | If it cannot be saved, reply with an error, never `200` |
| R3 | Deliver the same method, path, query and body bytes the sender sent |
| R4 | Retry failed deliveries with growing delays |
| R5 | Hold webhooks while the app is unreachable, and deliver soon after it returns |
| R6 | Continue after hookjar itself crashes or restarts |
| R7 | Show what is waiting, delivered and failed |
| R8 | Replay any stored webhook on request |
| R9 | Work with an app in any language, with no library to install |
| R10 | Run as one binary with one data file |
| R11 | When webhooks are waiting, send the ones marked important first |

## Targets

These are goals to test against, not measured results.

| Measure | Target |
|---|---|
| Time to reply to the sender | Under 50 ms for 99% of small webhooks, at 100 per second |
| Delay after the app comes back | Under 20 seconds until delivery starts again |
| Largest webhook | 25 MiB, enough for [GitHub's 25 MB limit][gh-size] |

## Not doing

- **Full high availability.** Each hookjar works alone with its own file. A second
  one can take over *receiving* (see [09 Deployment](09-deployment.md)), but not
  the webhooks the first one still holds.
- **Guaranteed order.** A retried webhook arrives after newer ones.
- **Exactly-once delivery.** It isn't possible over HTTP without the app's help.
- **Removing duplicates.** Each sender marks its events differently, so the app
  does this.
- **Sending webhooks to your customers.** That is a different product, such as Svix.
- **A tunnel.** On a laptop you still need something like `cloudflared` to get a
  public URL.
- **A web dashboard, alerts or user accounts** in the first version.

## Known limitation: verification handshakes

hookjar replies before your app sees the request, so it cannot pass your app's
answer back. Some senders need that answer once, when you register the URL:

- **Meta** (including WhatsApp) sends a `GET` and expects [`hub.challenge`][meta] back.
- **Slack** sends a `POST` and expects its [`challenge`][slack] back.

The first version does not support these senders. See the open questions in
[08 Decisions](08-decisions.md#open-questions).

[gh-fail]: https://docs.github.com/en/webhooks/using-webhooks/handling-failed-webhook-deliveries
[gh-size]: https://docs.github.com/en/webhooks/webhook-events-and-payloads
[stripe]: https://docs.stripe.com/webhooks/process-undelivered-events
[meta]: https://developers.facebook.com/docs/graph-api/webhooks/getting-started
[slack]: https://docs.slack.dev/reference/events/url_verification
