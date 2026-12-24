# Example apps

Two small apps that receive GitHub webhooks through hookjar. Both do the same:

| | Code |
|---|---|
| **Spring Boot** | [`GitHubController.java`](spring-boot/src/main/java/com/example/webhooks/GitHubController.java), [`GitHubSignature.java`](spring-boot/src/main/java/com/example/webhooks/GitHubSignature.java), [`Pushes.java`](spring-boot/src/main/java/com/example/webhooks/Pushes.java) |
| **Node** | [`app.js`](node/app.js) |

## What to copy into your own app

1. **Check the signature on the exact bytes**, before you parse the body. Many frameworks
   change the body when they parse it, and then the signature is wrong.
2. **Skip duplicates.** Save the sender's ID with a unique constraint, in the same
   transaction as your work. If the ID is already there, do nothing and reply `200`. If the
   work fails, the ID must not stay, or the next try looks like a duplicate.
3. **Reply `200` only when the work is done.** For every other reply, hookjar tries again
   later. You don't need a queue of your own, because hookjar waits up to 30 seconds
   (`--timeout`), and the sender already has its answer.

### Signatures with a time limit

Stripe also signs the time, and its library refuses a webhook that is older than 5
minutes. hookjar can deliver later than that, for example after your app was down for an
hour. So turn that check off, by passing `0` as the last argument:

```js
stripe.webhooks.constructEvent(body, signature, secret, 0)
```

```java
Webhook.constructEvent(new String(body, UTF_8), signature, secret, 0)
```

The signature itself is still checked. The time limit is there so that nobody can send a
stolen webhook again later. Rule 2 already takes care of that, as long as you don't delete
the saved IDs. Other senders, such as Slack, also sign the time. If you check it yourself,
leave that part out in the same way.

## Try it

Start one of the apps. Spring Boot needs Java 17 and Maven:

```bash
cd examples/spring-boot && mvn package
```

```bash
WEBHOOK_SECRET=secret java -jar target/webhooks.jar
```

Node needs version 22.13 or newer:

```bash
cd examples/node && npm ci
```

```bash
WEBHOOK_SECRET=secret npm start
```

In a second terminal, start hookjar:

```bash
cargo run -- listen --forward http://localhost:8080/webhooks --db try.db
```

In a third one, send what GitHub would send:

```bash
body='{"repository":{"full_name":"octo/hello"}}'
curl -i http://localhost:4000/github -d "$body" \
  -H 'Content-Type: application/json' -H 'X-GitHub-Event: push' -H 'X-GitHub-Delivery: 1' \
  -H "X-Hub-Signature-256: sha256=$(printf %s "$body" | openssl dgst -sha256 -hmac secret | sed 's/.* //')"
```

See what the app has done:

```bash
curl http://localhost:8080/pushes
```

Send it again, and the number stays the same. Stop the app, send it with another
`X-GitHub-Delivery`, and start the app again. It arrives within 15 seconds.

## With Spring Boot 3

The example uses Spring Boot 4. For version 3, change this:

- in `pom.xml`: `spring-boot-starter-web` instead of `spring-boot-starter-webmvc`
- in `Pushes.java`: `com.fasterxml.jackson.databind.ObjectMapper` instead of `JsonMapper`,
  `textValue()` instead of `stringValue()`, and add `throws IOException` to `save`

## Test

The same test runs both apps behind hookjar, on every pull request. It sends duplicates,
bodies that are hard to pass on unchanged, and webhooks while the app is down. It also
ends the app and hookjar with `kill -9` while they work. After you have built both apps:

```bash
cargo test --test examples -- --ignored
```
