# 06 Security

hookjar takes requests from the internet and passes them to an app that may trust
its own machine. That is the main risk.

## Risks and answers

| Risk | Answer |
|---|---|
| Strangers reach other parts of your app through hookjar | Put a path in `--forward`. Unsafe paths are rejected (below) |
| Fake webhooks | The app checks the sender's signature. hookjar keeps the bytes unchanged so this works |
| Someone fills the disk or memory | Body size, memory and time limits. When the disk is full, reply `503` |
| `--forward` leads back to hookjar | It recognizes its own webhooks and replies `508`. See [loops](02-architecture.md#loops) |
| Someone reads stored webhooks | The database file is readable only by its owner |
| Secrets appear on screen or in logs | `show` hides the query string and headers such as `Authorization`, `Cookie` and tokens. Logs never contain headers, bodies or query strings |
| A webhook contains codes that control the terminal | `list`, `show` and the log print them as text, such as `\u001b` |
| Traffic is read on the way | Use HTTPS in front of hookjar (below) |

## Keep outsiders on the webhook path

Your app sees hookjar's requests coming from the local machine. If it trusts
`localhost`, for example for admin pages, an outsider could use hookjar to reach
them.

**Always include a path in `--forward`:**

| | |
|---|---|
| Good | `--forward http://localhost:8080/webhooks` |
| Risky | `--forward http://localhost:8080` |

With the good form, only paths under `/webhooks` can be reached. `listen` prints a
warning if the address has no path.

A path like `/../admin` must not escape. hookjar replies `400` if any part of the
path, after decoding:

- is `.` or `..`, ignoring anything after a `;` (some Java servers treat `..;` as `..`)
- contains a `/` or `\` that was hidden by encoding, such as `%2F`

The scheme and the host always come from `--forward`. A request only adds its path and
query, so it cannot change where it goes.

Your app's reply is never sent back to the caller, so its content can't leak to an
outsider this way.

## Signatures

The first version does not check signatures, because every sender has its own
method. This means anyone who knows the URL can make hookjar store and forward a
request. **The app must check the signature.**

Fake requests also use disk space. A failed one is stored for 30 days, so watch
`status` on a public server.

## Network

- hookjar listens on `127.0.0.1` by default, so only the same machine can reach it.
  Tunnels such as `cloudflared` still work, because they run on that machine.
- hookjar does not do HTTPS itself. On a public server, put Caddy, nginx or a tunnel
  in front of it. [09 Deployment](09-deployment.md) shows how.
- With hookjar and the app on different machines, `--bind` must be a private address
  and the traffic between them should stay on a private network. For traffic that
  doesn't, use an `https://` address in `--forward`. hookjar delivers only if the system
  trusts the app's certificate.
- The health check can be reached from outside through the proxy. It only says whether
  hookjar is working.

## Stored data

Webhooks can contain names, emails and payment details. The database is not
encrypted, so use disk encryption if you need it. Choose `--keep` and
`--keep-failed` to match your own privacy rules.
