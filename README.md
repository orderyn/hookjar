# hookjar

A small server that sits in front of your app and receives webhooks for it. It saves
each one to disk, replies to the sender, then delivers it to your app and retries until
your app accepts it. If your app is down, webhooks wait until it is back.

> **Not ready to use yet.** The design is done and the code has just started. Only
> `--help` and `--version` work today.

```
Stripe, GitHub, ...  →  hookjar (saves, retries)  →  your app (any language)
```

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

Changes go on a feature branch and are merged through a pull request.

## License

[MIT](LICENSE)
