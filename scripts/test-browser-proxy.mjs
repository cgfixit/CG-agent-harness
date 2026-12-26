// Exercise the sidecar's HTTP proxy with real streams, without launching Chrome.
import assert from "node:assert/strict";
import crypto from "node:crypto";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import http from "node:http";
import { pipeline } from "node:stream";
import { urlToHttpOptions } from "node:url";
import { runInNewContext } from "node:vm";

const source = readFileSync(new URL("../browser/sidecar.mjs", import.meta.url), "utf8");
const origin = http.createServer();
origin.listen(0, "127.0.0.1");
await once(origin, "listening");
const base = `http://127.0.0.1:${origin.address().port}`;
const PROXY_AUTH = "Basic fixture";
let proxy;
let downstream;
const startProxy = runInNewContext(
  source.slice(source.indexOf("function quiet("), source.indexOf("// A task killed")) + "\nstartProxy",
  {
    http: {
      ...http,
      createServer(handler) {
        proxy = http.createServer((req, res) => {
          downstream = res;
          handler(req, res);
        });
        return proxy;
      },
    },
    crypto, pipeline, urlToHttpOptions, URL, Buffer, PROXY_AUTH,
    publicLookup: assert.fail, // IP literals skip DNS.
    allowed: (url) => new URL(url).origin === base,
    literalRefused: () => false, // The guard fixture grants this loopback origin.
  },
);
const port = await startProxy();
const timeout = setTimeout(() => {
  proxy.closeAllConnections();
  origin.closeAllConnections();
  assert.fail("proxy did not finish the closed response or the next request");
}, 5000);
const get = (path) => http.get({
  host: "127.0.0.1", port, path: base + path,
  headers: { "proxy-authorization": PROXY_AUTH },
});
try {
  // Hold the origin's headers until the client has gone and the proxy's
  // ServerResponse has closed. The upstream must then be torn down.
  const received = once(origin, "request");
  const client = get("/closed");
  client.on("error", (err) => assert.equal(err.code, "ECONNRESET"));
  const [, reply] = await received;
  const closed = once(downstream, "close");
  client.destroy();
  await closed;
  assert.equal(downstream.destroyed, true);
  const released = once(reply, "close");
  reply.writeHead(200);
  reply.write("partial");
  await released;
  assert.equal(downstream.headersSent, false);

  origin.once("request", (_, res) => res.end("ready"));
  const [response] = await once(get("/next"), "response");
  assert.equal(response.statusCode, 200);
  let body = "";
  for await (const chunk of response) body += chunk;
  assert.equal(body, "ready");
  console.log("closed response released, next request succeeded on the same proxy");
} finally {
  clearTimeout(timeout);
  proxy.close();
  origin.close();
}
