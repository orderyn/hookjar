# hookjar

A small server that sits in front of your app and receives webhooks for it. It saves
each one to disk, replies to the sender, then delivers it to your app and retries until
your app accepts it. If your app is down, webhooks wait until it is back.

> **Early version.** All the main features work, but there is no release yet, so you have to
> build it yourself.

```
Stripe, GitHub, ...  →  hookjar (saves, retries)  →  your app (any language)
```

## Try it

Here, your app takes webhooks at `http://localhost:8080/webhooks`:

```bash
cargo run -- listen --forward http://localhost:8080/webhooks --db try.db
```

In another terminal, send a webhook. A `200` means that it is on disk:

```bash
curl -i -d '{"hello":"world"}' http://localhost:4000/stripe
```

See how the delivery went:

```bash
cargo run -- list --db try.db
```

```bash
cargo run -- show 1 --db try.db
```

If your app is running, it got `POST /webhooks/stripe`. If it isn't, `list` says `app is
down`. Start it, and the webhook arrives within 15 seconds.

Send it again, for example after you fixed a bug in your app:

```bash
cargo run -- replay 1 --db try.db
```

Check whether you missed anything:

```bash
cargo run -- status --db try.db
```

`hookjar --help` shows all commands, and `hookjar listen --help` the options of one.

## Use it on a server

The **[user guide](docs/guide.md)** shows how to install hookjar, run it as a service, and put
it behind Caddy. It also covers updates and typical problems.

## Good to know

- **Your app can get the same webhook twice**, for example after a crash. It should skip
  events that it has already handled. The [example apps](examples/README.md) for Spring Boot
  and Node show how, and how to check signatures.
- **Webhooks can arrive late**, after your app was down. Stripe's library refuses those that
  are older than 5 minutes, unless you [turn that off](examples/README.md#signatures-with-a-time-limit).
- **Old webhooks are deleted automatically**, 7 days after your app accepted them, or 30
  days after they failed. `--keep` and `--keep-failed` change that. Webhooks that still
  wait for your app are never deleted.
- **Always put a path in `--forward`**, such as `/webhooks`. Then nobody can reach the rest
  of your app through hookjar. [More about security](docs/system-design/06-security.md)

## Design

Start with the [system design](docs/system-design/README.md). It covers what hookjar
promises, how delivery and retries work, and why.

## Development

You need [Rust](https://rustup.rs) 1.89 or newer. These are the checks that run on every
pull request:

```bash
cargo fmt --check
```

```bash
cargo clippy --all-targets --locked -- -D warnings
```

```bash
cargo test --locked
```

The [example apps](examples/README.md#test) have a test of their own, which needs Java and
Node.

Some of the tests kill hookjar with `kill -9` again and again, while webhooks arrive and
while they are delivered. They check that none it confirmed are lost.

Changes go on a feature branch and are merged through a pull request.

## License

[MIT](LICENSE)
