// A deploy restarts the dashboard. With systemd holding the listening socket
// new requests queue for the next process; requests already in flight (a
// message being sent) must finish instead of being cut off.
const test = require("node:test");
const assert = require("node:assert/strict");
const http = require("node:http");
const { EventEmitter } = require("node:events");
const { installGracefulShutdown } = require("../dist/gracefulShutdown");

test("SIGTERM lets an in-flight request finish, then exits", async () => {
  let release;
  const server = http.createServer((req, res) => { release = () => res.end("sent"); });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const proc = new EventEmitter();
  let exited = null;
  installGracefulShutdown(server, { proc, exit: (code) => { exited = code; }, timeoutMs: 5000 });
  const { port } = server.address();
  const reply = new Promise((resolve, reject) => http.get({ host: "127.0.0.1", port, path: "/" }, (res) => {
    let body = ""; res.on("data", (d) => (body += d)); res.on("end", () => resolve(body));
  }).on("error", reject));
  while (!release) await new Promise((r) => setTimeout(r, 5));
  proc.emit("SIGTERM");
  await new Promise((r) => setTimeout(r, 50));
  assert.equal(exited, null, "it waits for the request in flight");
  release();
  assert.equal(await reply, "sent");
  for (let i = 0; i < 100 && exited === null; i++) await new Promise((r) => setTimeout(r, 10));
  assert.equal(exited, 0);
});

test("a request that never finishes (an SSE stream) does not hold the exit past the timeout", async () => {
  const server = http.createServer((req, res) => { res.write(": connected\n\n"); });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const proc = new EventEmitter();
  let exited = null;
  installGracefulShutdown(server, { proc, exit: (code) => { exited = code; }, timeoutMs: 100 });
  const { port } = server.address();
  await new Promise((resolve) => http.get({ host: "127.0.0.1", port, path: "/events" }, (res) => { res.once("data", resolve); res.on("error", () => {}); }).on("error", () => {}));
  proc.emit("SIGTERM");
  for (let i = 0; i < 100 && exited === null; i++) await new Promise((r) => setTimeout(r, 10));
  assert.equal(exited, 0);
  server.closeAllConnections();
});

// With an app tab open there is always an SSE stream. Waiting for it made every
// dashboard restart queue new requests for the whole timeout.
test("an open SSE stream does not delay the exit, and a slow request beside it still finishes", async () => {
  let release;
  const server = http.createServer((req, res) => {
    if (req.url === "/events") {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(": connected\n\n");
    } else release = () => res.end("sent");
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const proc = new EventEmitter();
  let exited = null;
  installGracefulShutdown(server, { proc, exit: (code) => { exited = code; }, timeoutMs: 60_000 });
  const { port } = server.address();
  await new Promise((resolve) => http.get({ host: "127.0.0.1", port, path: "/events" }, (res) => { res.once("data", resolve); res.on("error", () => {}); }).on("error", () => {}));
  const reply = new Promise((resolve, reject) => http.get({ host: "127.0.0.1", port, path: "/send" }, (res) => {
    let body = ""; res.on("data", (d) => (body += d)); res.on("end", () => resolve(body));
  }).on("error", reject));
  while (!release) await new Promise((r) => setTimeout(r, 5));
  proc.emit("SIGTERM");
  await new Promise((r) => setTimeout(r, 200));
  assert.equal(exited, null, "the slow request is still running");
  release();
  assert.equal(await reply, "sent");
  for (let i = 0; i < 100 && exited === null; i++) await new Promise((r) => setTimeout(r, 10));
  assert.equal(exited, 0, "the stream alone does not hold the exit");
  server.closeAllConnections();
});
