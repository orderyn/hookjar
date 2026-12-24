# hookjar system design

**Status:** all features work: hookjar receives, saves and delivers webhooks, can replay them,
and deletes old ones. The first release is still missing. To use hookjar, read the
[user guide](../guide.md).

hookjar sits in front of your app and receives webhooks for it. It saves each
one to disk, replies to the sender, then delivers it to your app and retries
until your app accepts it.

```mermaid
flowchart LR
    S["Sender<br/>(Stripe, GitHub, ...)"] -->|1. webhook| H[hookjar]
    H -->|2. save| D[(SQLite file)]
    H -->|3. 200 OK| S
    H -->|4. deliver, retry| A["Your app<br/>(any language)"]
```

## The promise

> Once hookjar replies `200`, the webhook is on disk. It is then delivered **at
> least once**, or it stays visible as `failed` so you can replay it.

"At least once" means your app can sometimes get the same webhook twice, so it
must skip events it has already handled. [Delivery](04-delivery.md) explains why.

## Documents

| Document | Question it answers |
|---|---|
| [01 Requirements](01-requirements.md) | What problem are we solving, and what are we not doing? |
| [02 Architecture](02-architecture.md) | What are the parts, and how does a webhook move through them? |
| [03 Storage](03-storage.md) | What do we save, and when is it really safe? |
| [04 Delivery](04-delivery.md) | When do we retry, wait or give up? What happens after a crash? |
| [05 CLI](05-cli.md) | How do people use it? |
| [06 Security](06-security.md) | What can go wrong when it faces the internet? |
| [07 Testing](07-testing.md) | How do we prove the promise holds? |
| [08 Decisions](08-decisions.md) | Why did we choose this, and what is still open? |
| [09 Deployment](09-deployment.md) | Where does it run, and how do we add a backup? |

## Build order

| Step | What works at the end |
|---|---|
| 1. Receive | Webhooks are saved, and `list` and `show` display them |
| 2. Deliver | Webhooks reach your app, important ones first, with retries and waiting while it is down |
| 3. Recover | `replay`, `status` and automatic cleanup |
| 4. Prove | Crash tests, benchmark, user guide, first release |
