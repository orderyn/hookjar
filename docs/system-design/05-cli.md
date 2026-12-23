# 05 CLI

| Command | What it does |
|---|---|
| `hookjar listen` | Receives and delivers webhooks. This is the server |
| `hookjar status` | Is the app reachable? How many webhooks are waiting or failed? |
| `hookjar list` | Recent webhooks and their state |
| `hookjar show <id>` | One webhook: headers, body and every attempt |
| `hookjar replay <id>` | Sends it again |

All commands except `listen` work whether or not the server is running.

## listen

```bash
hookjar listen --forward http://localhost:8080/webhooks
```

| Option | Default | Meaning |
|---|---|---|
| `--forward <url>` | required | Where to deliver |
| `--port <port>` | `4000` | Port to listen on |
| `--bind <ip>` | `127.0.0.1` | Address to listen on. See [06 Security](06-security.md) before changing it |
| `--db <file>` | user data folder | Database file |
| `--max-attempts <n>` | `20` | Attempts before `failed` |
| `--timeout <time>` | `30s` | How long the app has to reply |
| `--concurrency <n>` | `10` | Deliveries at the same time |
| `--priority <path>` | none | Send webhooks arriving on this path first. Can be used several times |
| `--max-body <size>` | `25MiB` | Largest webhook accepted, up to `256MiB` |
| `--keep <time>` | `7d` | How long to keep delivered webhooks |
| `--keep-failed <time>` | `30d` | How long to keep failed webhooks |

Every option can also be an environment variable, such as `HOOKJAR_FORWARD`. That
suits containers. There is no config file in the first version.

**Choosing `--concurrency`:** multiply the webhooks per second by the seconds your app
needs for one. For example, 200 per second × 0.05 s = 10. Add some room, but don't go
above what the app can handle. A Spring Boot app, for example, often has only 10
database connections.

**Choosing `--priority`:** use the path that hookjar receives, not the path in your
app. `/stripe` matches `/stripe` and `/stripe/refunds`, but not `/stripe-test`. In an
environment variable, separate several paths with commas.

## status

This answers "did I miss anything?":

```
App       http://localhost:8080   DOWN for 4m (connection refused)
Waiting   37   oldest 4m ago
Failed    2    run: hookjar list --failed
```

## list

```
ID  RECEIVED  METHOD  PATH     STATE      TRIES  LAST RESULT
44  2s ago    POST    /stripe  pending    0      app is down
43  1m ago    POST    /github  delivered  1      200 in 38ms
42  9h ago    POST    /stripe  failed     20     500 in 12ms
```

Options: `--failed`, `--pending`, `--limit <n>` (default 20), and `--json` for scripts.

## show

Prints headers, body and attempts. JSON bodies are formatted for reading, and
`--raw` writes the exact bytes. The values of `Authorization` and `Cookie` are
hidden unless you pass `--secrets`.

## replay

```bash
hookjar replay 42
```

```bash
hookjar replay --failed
```

- `--to <url>` sends the webhook once to a different address, directly from the command,
  and prints the result. It is meant for testing: there are no retries, and the
  webhook's state doesn't change.
- `--failed` replays every event whose latest delivery failed, after showing how
  many and asking. `--yes` skips the question.
- Without `--to`, the running server sends the replay. If it isn't running, the replay
  is saved and sent when it starts. The command says so.

Some senders put a time in the signature and expect it to be recent. When you
replay an old webhook, your app may reject it for that reason.

## Health check

`GET /_hookjar/health` returns `200` when webhooks can be saved, otherwise `503`. A full
disk can still have room for a tiny write, so after a failed save it stays `503` until a
write of the same size works.

It shows nothing else. Paths under `/_hookjar/` are reserved and never
forwarded.

## Exit codes

`0` success, `1` something failed, `2` wrong usage.
