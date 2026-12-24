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
| `--timeout <time>` | `30s` | How long the app has to reply, up to `1h` |
| `--concurrency <n>` | `10` | Deliveries at the same time, up to `1000` |
| `--priority <path>` | none | Send webhooks arriving on this path first. Can be used several times |
| `--max-body <size>` | `25MiB` | Largest webhook accepted, up to `256MiB` |
| `--keep <time>` | `7d` | How long to keep delivered webhooks |
| `--keep-failed <time>` | `30d` | How long to keep failed webhooks |

Times are a number with `s`, `m`, `h` or `d`, such as `30s` or `7d`.

Every option can also be an environment variable, such as `HOOKJAR_FORWARD`. That
suits containers. There is no config file in the first version.

**Choosing `--concurrency`:** multiply the webhooks per second by the seconds your app
needs for one. For example, 200 per second × 0.05 s = 10. Add some room, but don't go
above what the app can handle. A Spring Boot app, for example, often has only 10
database connections.

**Choosing `--priority`:** use the path that hookjar receives, not the path in your
app. `/stripe` matches `/stripe` and `/stripe/refunds`, but not `/stripe-test`. In an
environment variable, separate several paths with commas.

**Choosing `--keep` and `--keep-failed`:** webhooks that are still waiting are never
deleted, however old they are. To keep everything, use a very long time such as `36500d`.
If you ask for a webhook that is already gone, `show` and `replay` say that it was deleted.
See [Cleanup](03-storage.md#cleanup).

## status

This answers "did I miss anything?":

```
Server    running
App       DOWN for 4m, can't reach http://localhost:8080: connection refused
Waiting   37, the oldest came 4m ago
Failed    2, see them with: hookjar list --failed
```

- `App` shows how the last try went while the app can be reached, for example
  `last try 12s ago: 200 in 38ms`.
- `Server` says `NOT RUNNING` if no `hookjar listen` uses this database. Then nobody
  checks the app, so `App` shows the last try too.
- Test sends with `replay --to` don't count here.

## list

```
ID  RECEIVED  METHOD  PATH     STATE      TRIES  LAST RESULT
44  2s ago    POST    /stripe  pending    0      app is down
43  1m ago    POST    /github  delivered  1      200 in 38ms
42  9h ago    POST    /stripe  failed     20     500 in 12ms
```

Options: `--failed`, `--pending`, `--limit <n>` (default 20), and `--json` for scripts:

```json
[
  {
    "id": 42,
    "received_at": "2026-12-23T14:54:12.377Z",
    "method": "POST",
    "path": "/stripe",
    "state": "failed",
    "tries": 20,
    "last_result": { "status": 500, "error": null, "duration_ms": 12 }
  }
]
```

`last_result` is `null` before the first try, and its `status` is `null` if there was no
HTTP reply. Paths are shown without the query string, because it can contain secrets.

## show

Prints the headers, every try, and the body. The body comes last, so nothing in it can
look like it came from hookjar.

```
Webhook   45
Received  2026-12-23 14:54:12 UTC (1s ago)
Request   POST /github
State     pending, 1 try, the next in 1s

Headers
  content-type: application/json

Tries
  2026-12-23 14:54:12 UTC  500 in 38ms
    no such column: orders.paid

Body (15 bytes)
{
  "id": "evt_1"
}
```

- For a webhook that is still waiting, `State` says when the next try is, or that the app
  is down.
- Under a failed try is the start of what the app replied. That often names the bug.
- After a replay, the new tries have their own heading, `Tries after a replay`. Test sends
  are under `Test, sent to` and the address.
- JSON bodies get line breaks and indents. Nothing else in them changes.
- `--raw` prints only the body, with its exact bytes. Use it to save the body to a file.
- The query string is hidden unless you pass `--secrets`. So is the value of every header
  whose name contains `authorization`, `cookie`, `token`, `secret`, `password`, `api-key`
  or `apikey`.
- Webhooks come from strangers, so control characters are printed as codes such as
  `\u001b`. Otherwise a webhook could change what your terminal shows. `--raw` doesn't do
  this.

## replay

```bash
hookjar replay 42
```

```bash
hookjar replay --failed
```

- The running server sends the replay, within about a second, and retries it like a new
  webhook. If the server isn't running, the replay is saved and sent when it starts. The
  command says so, and also if your app is down.
- A webhook that is still being retried isn't sent twice. Its next try is moved to now.
- `--failed` replays every event whose latest delivery failed, the oldest first, after
  showing how many and asking. `--yes` skips the question. Many are saved in small steps, so
  that new webhooks are still answered quickly: 100,000 take about 20 seconds.
- `--to <url>` sends the webhook once to a different address, directly from the command,
  and prints the result. Like with `--forward`, the webhook's own path is added to the
  address. It is meant for testing: there are no retries, and the webhook's state doesn't
  change. The exit code is `1` if that address can't be reached or didn't accept it.

Some senders put a time in the signature and expect it to be recent. When you
replay an old webhook, your app may reject it for that reason. The same can happen after
your app was down for a while. See
[Signatures with a time limit](../../examples/README.md#signatures-with-a-time-limit).

## Health check

`GET /_hookjar/health` returns `200` when webhooks can be saved, otherwise `503`. A full
disk can still have room for a tiny write, so after a failed save it stays `503` until a
write of the same size works.

It shows nothing else. Paths under `/_hookjar/` are reserved and never
forwarded.

## Exit codes

`0` success, `1` something failed, `2` wrong usage.
