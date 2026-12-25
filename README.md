# hookjar

A small server that sits in front of your app and receives webhooks for it. It saves
each one to disk, replies to the sender, then delivers it to your app and retries until
your app accepts it. If your app is down, webhooks wait until it is back.

> **Early version.** Until 1.0, options and commands can still change.
> [What is new](CHANGELOG.md)

```
Stripe, GitHub, ...  →  hookjar (saves, retries)  →  your app (any language)
```

## Install

hookjar is one file, and needs nothing else.

**Linux** (Ubuntu 20.04, Debian 10, RHEL 8 or newer, on Intel, AMD or ARM):

```bash
curl -fsSL https://github.com/orderyn/hookjar/releases/latest/download/hookjar-linux-$(uname -m).tar.gz | tar xz hookjar
```

**macOS** (11 or newer, on Apple or Intel processors):

```bash
curl -fsSL https://github.com/orderyn/hookjar/releases/latest/download/hookjar-macos.tar.gz | tar xz hookjar
```

Then, on both:

```bash
sudo mkdir -p /usr/local/bin && sudo install hookjar /usr/local/bin/
```

**Windows:** download
[hookjar-windows-x86_64.zip](https://github.com/orderyn/hookjar/releases/latest/download/hookjar-windows-x86_64.zip),
and unpack `hookjar.exe`.

**Everything else**, such as Alpine Linux: install [Rust](https://rustup.rs) and a C compiler,
then build it:

```bash
cargo install --locked --git https://github.com/orderyn/hookjar
```

## Try it

Here, your app takes webhooks at `http://localhost:8080/webhooks`:

```bash
hookjar listen --forward http://localhost:8080/webhooks --db try.db
```

In another terminal, send a webhook. A `200` means that it is on disk:

```bash
curl -i -d '{"hello":"world"}' http://localhost:4000/stripe
```

See how the delivery went:

```bash
hookjar list --db try.db
```

```bash
hookjar show 1 --db try.db
```

If your app is running, it got `POST /webhooks/stripe`. If it isn't, `list` says `app is
down`. Start it, and the webhook arrives within 15 seconds.

Send it again, for example after you fixed a bug in your app:

```bash
hookjar replay 1 --db try.db
```

Check whether you missed anything:

```bash
hookjar status --db try.db
```

`hookjar --help` shows all commands, and `hookjar listen --help` the options of one.

## Use it on a server

The **[user guide](docs/guide.md)** shows how to run hookjar as a service, and put it behind
Caddy. It also covers updates and typical problems.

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

To publish a new version:

1. In a pull request, change `version` in `Cargo.toml`, and describe the new version in
   `CHANGELOG.md`. GitHub then builds the downloads and tries each of them on its own system.
2. After merging it, open [Release](https://github.com/orderyn/hookjar/actions/workflows/release.yml)
   and press "Run workflow". It builds and tries them again, and then publishes them.

## License

[MIT](LICENSE)
