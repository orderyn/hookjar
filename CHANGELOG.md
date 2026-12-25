# Changelog

## 0.1.0

The first version.

- Receives webhooks for your app, saves each one to disk, and only then replies `200`
- Delivers them to your app with the exact same body, and retries for hours until your app accepts them
- Waits while your app is down, and sends everything when it is back
- `--priority` sends important webhooks first, such as payments
- `status`, `list` and `show` tell you whether you missed anything, and why a webhook failed
- `replay` sends a webhook again, or all that failed
- Deletes old webhooks automatically

To install it, see the [README](https://github.com/orderyn/hookjar#install). To set it up on a server, follow the [user guide](https://github.com/orderyn/hookjar/blob/main/docs/guide.md).

This is an early version. Until 1.0, options and commands can still change.
