#!/usr/bin/env bash
# try.sh HOOKJAR: checks that a download works, by delivering a webhook with it.
# It needs only bash, so that it also runs on a bare system.
set -euo pipefail

hookjar=$1
dir=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

"$hookjar" --version

# A second hookjar plays the app.
"$hookjar" listen --port 4801 --db "$dir/app.db" --forward http://127.0.0.1:9/none &
"$hookjar" listen --port 4800 --db "$dir/hookjar.db" --forward http://127.0.0.1:4801/webhooks &

post() {
  exec 3<>/dev/tcp/127.0.0.1/4800
  printf 'POST /github HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Length: 5\r\n\r\nhello' >&3
  head -n 1 <&3 | grep -F ' 200 '
}

wait_for() {
  for _ in {1..60}; do
    if "$@" 2>/dev/null; then return; fi
    sleep 0.5
  done
  echo "waited too long for: $*" >&2
  exit 1
}

delivered() { "$hookjar" list --json --db "$dir/hookjar.db" | grep -F '"delivered"'; }

wait_for post
wait_for delivered
"$hookjar" show 1 --db "$dir/app.db" | grep -F 'POST /webhooks/github'
[ "$("$hookjar" show 1 --raw --db "$dir/app.db")" = hello ]
echo "it works"
