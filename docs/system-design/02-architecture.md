# 02 Architecture

hookjar is one process. The CLI commands are the same binary, reading and
writing the same SQLite file.

```mermaid
flowchart TB
    Sender -->|HTTP| Receiver
    subgraph listen["hookjar listen"]
        Receiver --> Writer
        Dispatcher --> Forwarder
        Forwarder -->|result| Writer
        Cleaner --> Writer
    end
    Writer --> DB[(SQLite file)]
    DB -->|due deliveries| Dispatcher
    Forwarder -->|HTTP| App[Your app]
    CLI["hookjar list, show,<br/>status, replay"] <--> DB
```

| Part | Job |
|---|---|
| **Receiver** | Accepts the HTTP request, checks size and path, hands it to the Writer, and replies only after the save finishes |
| **Writer** | The only part of the server that writes to the database. Groups waiting writes into one commit |
| **Dispatcher** | The one job that picks what to send. Starts due deliveries, up to a limit, and tracks whether the app is reachable |
| **Forwarder** | Sends one webhook to the app and reports the result. Up to 10 run at once |
| **Cleaner** | Deletes old finished webhooks, in small steps between the Writer's other work |
| **CLI** | Shows stored webhooks and adds replays |

## Normal path

```mermaid
sequenceDiagram
    participant S as Sender
    participant R as Receiver
    participant W as Writer
    participant F as Dispatcher and Forwarder
    participant A as Your app
    S->>R: POST /stripe
    R->>W: save event and delivery
    W->>W: commit and sync to disk
    W-->>R: saved, id 42
    R-->>S: 200 OK
    W-->>F: wake up, new work
    F->>A: POST /webhooks/stripe
    A-->>F: 200 OK
    F->>W: mark delivered
```

The reply never waits for your app, so a slow app cannot cause a timeout at the
sender.

## Replies to the sender

| Situation | Reply |
|---|---|
| Saved to disk | `200`, empty body |
| Unsafe path (see [06 Security](06-security.md)), or the body ends early | `400` |
| Method other than `POST`, `PUT` or `PATCH` | `405` |
| Request body arrives too slowly | `408` |
| Body over the size limit | `413` |
| More than 100 headers, or very large ones (the limit is between 64 and 128 KiB, depending on how they arrive) | `431` |
| Disk full, database error, or overloaded | `503` |
| This hookjar sent it itself (see [loops](#loops)) | `508` |

After a `503`, senders that retry will try again later. If a save finishes just
after we gave up waiting for it, the webhook is stored even though the sender saw
`503`. The result can be a duplicate, never a loss.

## What the app receives

**URL.** The incoming path is added to the `--forward` address. A lone `/` adds
nothing.

| `--forward` | Sender calls | App receives |
|---|---|---|
| `http://localhost:8080/webhooks` | `/stripe?a=1` | `/webhooks/stripe?a=1` |
| `http://localhost:8080/webhooks` | `/` | `/webhooks` |
| `http://localhost:8080` | `/hooks/github` | `/hooks/github` |

**Body.** The exact bytes, never parsed or decompressed, so signature checks
still work. If the connection breaks before the whole body arrives, nothing is
saved: half a webhook is worse than an error the sender can see.

**Headers.** All of the sender's headers, except:

- Headers that only concern one connection are dropped, such as `Connection`,
  `Transfer-Encoding` and `Expect`.
- `Host` and `Content-Length` are set for the new request. The original host goes
  in `X-Forwarded-Host` if that header isn't already there.
- `Hookjar-Event-Id`, `Hookjar-Attempt` and `Hookjar-Instance` are added. Other
  `Hookjar-*` headers from the sender are removed.

Some senders sign the full public URL, as [Twilio does][twilio]. For those, the
app must check the signature against the public URL, not the local one.

### Loops

If `--forward` leads back to hookjar by mistake, one webhook could be sent around
forever and be saved again each time. So every hookjar picks a random ID when it starts,
and puts it in the `Hookjar-Instance` header of everything it sends. When it receives a
webhook with its own ID, it replies `508` and doesn't save it. Two hookjars in a row are
fine.

## Limits

| Limit | Default | Reason |
|---|---|---|
| Body size | 25 MiB | Protects memory and disk |
| Bodies held in memory | 256 MiB for receiving, and as much for sending | Many large requests cannot exhaust memory. With small webhooks, hookjar needs about 15 MB. It stayed below 900 MB in our worst test: 400 clients that send 25 MiB webhooks, and an app that never reads them |
| Open connections | 512 | More wait until one closes |
| Time for a new connection to send its first headers | 10 s | A client that stalls can't hold a connection |
| Time for a body to arrive | 30 s | The same |
| Idle time of a reused connection | 150 s | Must be longer than the proxy's own limit (Caddy: 2 minutes), or hookjar could close a connection just as the proxy uses it |
| Deliveries at the same time | 10 | An app that just restarted is not flooded |
| Time for the app to accept a connection | 5 s | An app that needs longer is down, not slow |
| Idle time of a connection to the app | 1 s | Apps close idle connections too, some after 2 seconds. A webhook sent at that very moment would fail |
| Wait for a save | 5 s | Reply `503` before the sender gives up |

## Shutdown

On Ctrl+C or `SIGTERM`, hookjar stops accepting requests, gives running deliveries
up to 10 seconds, then exits. Unfinished ones stay `pending` and continue at the
next start.

## Libraries

| Need | Choice |
|---|---|
| Async runtime | `tokio` |
| HTTP server | `hyper`. `axum` is built on it, but its server can't time out clients that stall |
| HTTP client | `hyper` again. It sends every address exactly as it is, while `reqwest` changed `{` to `%7B` |
| HTTPS to the app | `rustls`, with the certificates that the system trusts |
| Database | `rusqlite` with SQLite built in, so users install nothing |
| CLI | `clap` |
| Logs | `tracing` |

[twilio]: https://www.twilio.com/docs/usage/webhooks/webhooks-security
