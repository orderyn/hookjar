// An app that receives GitHub webhooks through hookjar and saves each push once.

import { createHmac, timingSafeEqual } from "node:crypto";
import { DatabaseSync } from "node:sqlite";
import express from "express";

const { WEBHOOK_SECRET, PORT = "8080", DATABASE = "example.db" } = process.env;
if (!WEBHOOK_SECRET) {
  throw new Error("set WEBHOOK_SECRET to the secret that you gave GitHub");
}

const db = new DatabaseSync(DATABASE);
db.exec(`
  CREATE TABLE IF NOT EXISTS webhooks (id TEXT PRIMARY KEY);
  CREATE TABLE IF NOT EXISTS pushes (repository TEXT NOT NULL);
`);
const addWebhook = db.prepare("INSERT OR IGNORE INTO webhooks (id) VALUES (?)");
const addPush = db.prepare("INSERT INTO pushes (repository) VALUES (?)");
const countPushes = db.prepare("SELECT repository, count(*) AS count FROM pushes GROUP BY repository");

const app = express();

// GitHub signs the exact bytes, so don't use express.json() here. Without a limit of
// your own, Express refuses everything above 100 KB.
const exactBytes = express.raw({ type: () => true, limit: "25mb" });

app.post("/webhooks/github", exactBytes, (request, response) => {
  // Express has no body object if the request is empty.
  const body = request.body ?? Buffer.alloc(0);
  if (!isSigned(body, request.get("X-Hub-Signature-256"))) {
    return response.sendStatus(401);
  }
  if (request.get("X-GitHub-Event") === "push") {
    savePush(request.get("X-GitHub-Delivery"), body);
  }
  // Only now is all work done. After an error above, Express replies 500 instead, and
  // hookjar tries again later.
  response.sendStatus(200);
});

// To see what this app has done.
app.get("/pushes", (request, response) => {
  const rows = countPushes.all();
  response.json(Object.fromEntries(rows.map((row) => [row.repository, row.count])));
});

function isSigned(body, signature = "") {
  const expected = "sha256=" + createHmac("sha256", WEBHOOK_SECRET).update(body).digest("hex");
  const [a, b] = [Buffer.from(signature), Buffer.from(expected)];
  return a.length === b.length && timingSafeEqual(a, b);
}

// The same webhook can come twice. Its ID and the work are saved in one transaction, so
// either both are there or neither.
function savePush(id, body) {
  db.exec("BEGIN IMMEDIATE");
  try {
    const isNew = addWebhook.run(id).changes === 1;
    if (isNew) {
      const push = JSON.parse(body);
      addPush.run(push.repository.full_name);
    }
    db.exec("COMMIT");
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }
}

// Only this machine can reach the app, so all webhooks have to come through hookjar.
app.listen(Number(PORT), "127.0.0.1", (error) => {
  if (error) throw error;
  console.log(`listening on http://127.0.0.1:${PORT}`);
});
