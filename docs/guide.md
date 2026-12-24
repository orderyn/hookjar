# User guide

This guide sets up hookjar on a Linux server, in front of your app:

```
Stripe, GitHub, ...  →  Caddy (HTTPS)  →  hookjar (saves, retries)  →  your app
```

1. [Prepare your app](#1-prepare-your-app)
2. [Install hookjar](#2-install-hookjar)
3. [Run it as a service](#3-run-it-as-a-service)
4. [Put it behind Caddy](#4-put-it-behind-caddy)
5. [Tell the senders](#5-tell-the-senders)

After that: [everyday use](#everyday-use), [settings](#settings),
[update, move, remove](#update-move-remove) and [problems](#problems).

In the examples, your app runs on the same server at port 8080, and receives GitHub webhooks
at `/webhooks/github`. Replace these, and `example.com`, with your own. If you only want to
look at hookjar on your own computer, [try it](../README.md#try-it) first.

## 1. Prepare your app

Your app needs three things, also without hookjar:

- It checks the sender's signature. hookjar doesn't, so anyone can send it something.
- It skips webhooks that it has already handled, because the same one can come twice.
- It replies `200` only when its work is done. After any other reply, hookjar tries again.

The [example apps](../examples/README.md) for Spring Boot and Node show how.

## 2. Install hookjar

There are no downloads yet, so you build it yourself. On Ubuntu or Debian, install a C
compiler first:

```bash
sudo apt install build-essential
```

Then [install Rust](https://rustup.rs), and build hookjar:

```bash
cargo install --locked --git https://github.com/orderyn/hookjar
```

Put it where the whole system can use it:

```bash
sudo install ~/.cargo/bin/hookjar /usr/local/bin/
```

It is this one file. If your server is too small to build it, build it on another computer
with the same Linux version and type of processor, and copy the file.

## 3. Run it as a service

As a service, hookjar starts with the server and comes back after a crash. Give it its own
user, so that it can't touch anything else:

```bash
sudo useradd --system --home-dir /var/lib/hookjar --shell /usr/sbin/nologin hookjar
```

Create the service. Change the address after `--forward` to your app's:

```bash
sudo tee /etc/systemd/system/hookjar.service > /dev/null <<'EOF'
[Unit]
Description=hookjar receives webhooks for the app
After=network.target
# Never give up restarting it.
StartLimitIntervalSec=0

[Service]
User=hookjar
ExecStart=/usr/local/bin/hookjar listen --forward http://localhost:8080/webhooks
Restart=always
RestartSec=1

# It can only write to its own folder, /var/lib/hookjar.
StateDirectory=hookjar
StateDirectoryMode=0700
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF
```

**Always keep a path in `--forward`**, such as `/webhooks`. Then nobody can reach the rest of
your app through hookjar.

Start it, now and whenever the server starts:

```bash
sudo systemctl enable --now hookjar
```

Check that it runs:

```bash
sudo -u hookjar hookjar status
```

```
Server    running
App       nothing was sent to it yet
Waiting   0
Failed    0
```

All hookjar commands need `sudo -u hookjar` in front, because only that user can read the
webhooks.

## 4. Put it behind Caddy

Caddy gets HTTPS certificates by itself. Install it [from its own
site](https://caddyserver.com/docs/install). The one that comes with Ubuntu 24.04 is too old:
with it, senders get errors while hookjar restarts.

Put this into `/etc/caddy/Caddyfile`:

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

Webhooks now go to hookjar, and everything else straight to your app. `lb_try_duration`
makes Caddy wait while hookjar restarts, so senders don't notice an update.

Load it:

```bash
sudo systemctl reload caddy
```

Check the whole way from outside. This must say `200`. The first time, Caddy may need a
moment to get the certificate:

```bash
curl -i https://example.com/webhooks/_hookjar/health
```

Nobody can reach hookjar's port 4000 from another machine. Make sure that the same is true for
your app's port 8080, so that nobody can go around Caddy and hookjar.

## 5. Tell the senders

Give each sender its own name after `/webhooks/`:

| Sender | Address to enter there | Your app receives |
|---|---|---|
| GitHub | `https://example.com/webhooks/github` | `POST /webhooks/github` |
| Stripe | `https://example.com/webhooks/stripe` | `POST /webhooks/stripe` |

The name is needed. Without it, `https://example.com/webhooks` goes straight to your app.

If your app already used such an address, you don't have to change anything at the sender.

Most senders have a button to send a test. Then look whether it arrived:

```bash
sudo -u hookjar hookjar list
```

```
ID  RECEIVED  METHOD  PATH     STATE      TRIES  LAST RESULT
1   3s ago    POST    /github  delivered  1      200 in 38ms
```

**The sender now sees a `200` as soon as hookjar has saved the webhook.** Whether your app
accepted it, you see only here.

Your app can now crash, restart or be updated without missing a webhook. If the whole server
goes down, hookjar is down too. If you need more, use
[two servers](system-design/09-deployment.md#two-servers).

## Everyday use

**Did I miss anything?** For example, after your app was down:

```bash
sudo -u hookjar hookjar status
```

**Why did it fail?** This shows the webhook, and what your app replied to each try:

```bash
sudo -u hookjar hookjar show 1
```

**Send it again**, after you fixed the bug:

```bash
sudo -u hookjar hookjar replay 1
```

Or all that failed:

```bash
sudo -u hookjar hookjar replay --failed
```

**What does hookjar do right now?** Its log says so:

```bash
sudo journalctl -u hookjar -f
```

**Get an alarm** if hookjar stops working or the disk is full: let an uptime monitor call
`https://example.com/webhooks/_hookjar/health`. It doesn't say anything about your app, so
watch that too.

## Settings

Add options to the `ExecStart` line in `/etc/systemd/system/hookjar.service`. These are the
ones you are most likely to need:

| Option | Default | When to use it |
|---|---|---|
| `--priority /stripe` | none | Payments should not wait behind a thousand other webhooks |
| `--timeout 2m` | `30s` | Your app needs longer for one webhook |
| `--concurrency 5` | `10` | Your app can't handle 10 webhooks at the same time |
| `--keep 30d` | `7d` | You want to look at delivered webhooks for longer |
| `--keep-failed 90d` | `30d` | The same for failed ones |

`hookjar listen --help` shows all, and [05 CLI](system-design/05-cli.md#listen) explains
them. Then restart it:

```bash
sudo systemctl daemon-reload
```

```bash
sudo systemctl restart hookjar
```

## Update, move, remove

**Update:** repeat the two commands from [Install hookjar](#2-install-hookjar) that build and
copy it, then restart it.

**Move to another server:** set up hookjar there, but don't start it yet. Stop the old one,
and copy the whole folder `/var/lib/hookjar`. Then, on the new server:

```bash
sudo chown -R hookjar: /var/lib/hookjar
```

Start it, and it continues where the old one stopped. Don't copy the folder while hookjar is
running, because the copy can be incomplete.

**Remove:** let Caddy send the webhooks straight to your app again. When `status` says that 0
are waiting, stop the service:

```bash
sudo systemctl disable --now hookjar
```

The webhooks stay in `/var/lib/hookjar` until you delete that folder.

## Problems

| What you see | What it means |
|---|---|
| `there is no database at /home/...` | `sudo -u hookjar` is missing in front of the command |
| App is `DOWN` | Your app isn't running, or `--forward` has the wrong port. hookjar tries again every 15 seconds and then sends everything that waits |
| Last result `401` or `400` | Your app probably refused the signature. Check its secret, that it uses the [exact bytes](../examples/README.md#what-to-copy-into-your-own-app), and the [time limit](../examples/README.md#signatures-with-a-time-limit) |
| Last result `404` | Your app has nothing at this address. hookjar adds the path in `list` to the one in `--forward` |
| Last result `508` | `--forward` leads back to hookjar instead of your app |
| The sender gets an error, such as `502` | Usually, hookjar isn't running. `sudo journalctl -u hookjar -n 20` says why |
| It does, although hookjar runs | hookjar refused the webhook. `sudo journalctl -u hookjar -g 'WARN refused'` says why. For example, the disk is full, or the webhook is larger than `--max-body` |
| Your app gets a webhook, but `list` doesn't show it | It went around hookjar. Check the address at the sender |
| Your app does its work twice | It has to [skip duplicates](#1-prepare-your-app) |
