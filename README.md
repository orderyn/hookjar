# hookjar

A small server that sits in front of your app and receives webhooks for it. It saves
each one to disk, replies to the sender, then delivers it to your app and retries until
your app accepts it. If your app is down, webhooks wait until it is back.

> **Not ready to use yet.** hookjar can receive webhooks, save them safely, and show them
> to you. Delivering them to your app isn't built yet.

```
Stripe, GitHub, ...  →  hookjar (saves, retries)  →  your app (any language)
```

## Try it

```bash
cargo run -- listen --db try.db
```

In another terminal, send a webhook. A `200` means that it is on disk:

```bash
curl -i -d '{"hello":"world"}' http://localhost:4000/stripe
```

See what arrived:

```bash
cargo run -- list --db try.db
```

```bash
cargo run -- show 1 --db try.db
```

`hookjar --help` shows all commands, and `hookjar listen --help` the options of one.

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

The tests include one that kills hookjar with `kill -9` while webhooks arrive, and checks
that none it confirmed are lost.

Changes go on a feature branch and are merged through a pull request.

## License

[MIT](LICENSE)
