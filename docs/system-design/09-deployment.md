# 09 Deployment

hookjar is a separate program in front of your app. Only webhooks go through it.
Normal visitors go straight to the app. The [user guide](../guide.md) shows how to set it up,
step by step. This page explains why it looks like that.

## One server

This is the setup to start with.

```mermaid
flowchart LR
    I[Internet] --> C[Caddy]
    C -->|"/webhooks/*"| H["hookjar :4000"]
    H --> A["Your app :8080"]
    C -->|everything else| A
```

```
example.com {
    handle_path /webhooks/* {
        reverse_proxy localhost:4000 {
            lb_try_duration 15s
        }
    }
    handle {
        reverse_proxy localhost:8080
    }
}
```

```bash
hookjar listen --forward http://localhost:8080/webhooks --priority /stripe
```

`handle_path` removes `/webhooks` and hookjar adds it back, so nothing changes for the
sender or the app:

| Step | Path |
|---|---|
| Sender calls | `/webhooks/github` |
| hookjar receives | `/github` |
| App receives | `/webhooks/github` |

`lb_try_duration` makes Caddy wait while hookjar can't be reached. A restart of hookjar takes
up to 10 seconds, because it lets running deliveries end. We tested it while six senders sent
without a pause:

| | Webhooks that got a `502` |
|---|---|
| 20 restarts | 0 of 1,830 |
| 20 times `kill -9` | 12 of 844, which were being received at that moment |

Without the line, 122 of 446 got a `502` during two restarts and two `kill -9`.

**What it covers:** the app crashing, restarting or being deployed, and hookjar restarting.
**What it doesn't:** the whole server going down.

## Two servers

A second hookjar on another server keeps receiving when the first is down.

```mermaid
flowchart LR
    I[Internet] --> C[Caddy]
    C -->|normally| H1["hookjar 1<br/>own SQLite file"]
    C -.->|if 1 is down| H2["hookjar 2<br/>own SQLite file"]
    H1 --> A[Your app]
    H2 --> A
```

```
example.com {
    handle_path /webhooks/* {
        reverse_proxy 10.0.0.1:4000 10.0.0.2:4000 {
            lb_policy first
            health_uri /_hookjar/health
            health_interval 5s
            lb_try_duration 5s
            fail_duration 10s
            transport http {
                dial_timeout 1s
                keepalive off
            }
        }
    }
    handle {
        reverse_proxy 10.0.0.3:8080
    }
}
```

On each server, with its own address in `--bind`:

```bash
hookjar listen --bind 10.0.0.1 --forward http://10.0.0.3:8080/webhooks
```

| Line | Why |
|---|---|
| `lb_policy first` | Uses the second only when the first is down, so nearly everything is in one list |
| `health_uri`, `health_interval` | Checks every 5 seconds whether each hookjar works |
| `lb_try_duration` | If a connection fails, keeps trying for up to 5 seconds |
| `fail_duration` | **Needed.** After a failed connection, skips that hookjar for 10 seconds, so the next try goes to the other one |
| `dial_timeout` | Gives up on a server that doesn't answer at all after 1 second |
| `keepalive off` | **Needed.** Uses a new connection for each webhook. On an old one, Caddy can't tell that the server is gone. This takes 0.3 ms |

We tested this with Caddy 2.11.9 and two hookjars:

| The first hookjar... | First webhook afterwards | Later ones |
|---|---|---|
| Crashed (connection refused) | Accepted by the second after 0.25 s | No delay |
| Lost its whole server (no answer) | Accepted by the second after 1.25 s | No delay |

Without `fail_duration`, Caddy kept retrying the dead one and the sender got a `502`, until
the next health check.

Without `keepalive off`, a webhook that Caddy sent on an old connection to the lost server
had no answer after 15 seconds. Most senders give up before that.

**Limits of this setup**

- Each hookjar delivers only what it saved. If the first goes down with 30 waiting, those
  30 wait until it returns. If its disk is lost, so are they.
- A webhook that is being received at the very moment of a crash gets an error, because
  Caddy can't know whether it was saved.
- `status`, `list` and `replay` show one hookjar only, and both can have a webhook 42.
- If both are sending, the app gets up to twice `--concurrency`.
- Caddy is still a single point of failure.
- Two hookjars can't share one database file. The second refuses to start.

You don't need this for speed. See [very large bursts](03-storage.md#very-large-bursts).

## Which Caddy

Use Caddy from [its own site](https://caddyserver.com/docs/install). **Don't use Caddy 2.6.2**,
which Ubuntu 24.04 ships:

- After a failed connection, its next try often fails too if the webhook has a body. The
  sender gets a `502`.
- Its option `buffer_requests` seems to solve that, but then it can send **the body of another
  webhook**. In our test, 35 of 411 were wrong, also without hookjar. hookjar can't notice
  this.

## On a laptop

No Caddy is needed. Run hookjar, then point a tunnel at port 4000:

```bash
cloudflared tunnel --url http://localhost:4000
```
