const assert = require("node:assert/strict");
const { chromium } = require("playwright-core");
const { WebSocket, WebSocketServer } = require("ws");

const fixture = JSON.parse(process.env.CAIRNWORLD_BROWSER_FIXTURE ?? "null");

// How Chrome is started. Playwright finds the installed Google Chrome on any platform; CHROME selects a different
// executable.
function launchOptions() {
  const chosen = process.env.CHROME ? { executablePath: process.env.CHROME } : { channel: "chrome" };
  return { ...chosen, headless: true, args: ["--no-sandbox"] };
}

// `cookie` is the session the page acts as: the fixture's owner unless a check says otherwise (an empty one is
// signed out).
async function forward(request, response, path = request.url, data, cookie = fixture.cookie) {
  const init = data === undefined
    // No explicit JSON body: relay the real incoming request's own method
    // and body verbatim (e.g. a real HTML <form method="post"> submission),
    // not always a GET - a script only supplies path/data for its own
    // synthetic requests (the page shell, scripted fixture data).
    ? {
      method: request.method,
      headers: { cookie, ...(request.headers["content-type"] ? { "content-type": request.headers["content-type"] } : {}) },
      body: request.method === "GET" || request.method === "HEAD" ? undefined : request,
      duplex: request.method === "GET" || request.method === "HEAD" ? undefined : "half",
    }
    : {
      method: "POST", headers: { "content-type": "application/json", cookie: fixture.cookie }, body: JSON.stringify(data),
    };
  // Manual, not fetch()'s default auto-follow: a real browser navigation
  // (e.g. a plain <form method="post">) must see the real 303 and Location
  // itself and perform its own redirect, or its resulting URL and the
  // status a test observes would both be wrong.
  const result = await fetch(fixture.base + path, { ...init, redirect: "manual" });
  const headers = { "content-type": result.headers.get("content-type") ?? "text/plain" };
  if (result.headers.has("location")) headers.location = result.headers.get("location");
  response.writeHead(result.status, headers);
  response.end(Buffer.from(await result.arrayBuffer()));
}

// Proxies a websocket upgrade at `path` on the test's own Node server
// straight through to the real Axum server at `fixture.base`, verbatim in
// both directions - the production Store/Game/routes/broadcast stay in the
// exercised path, unlike a JavaScript-side WebSocketServer standing in for
// the real socket. `request.url` must equal `path` (query string included);
// a script forwards only the exact real path its own test drives. Errors on
// either leg are reported through the test's own HTTP `server` (the same
// object `checkBrowser` already listens for "error" on), so a proxy failure
// fails the check exactly like a forwarded HTTP request failure would.
// The same for a page that opens several sockets: each address in `paths` is forwarded to itself.
function forwardWebSockets(errorServer, ...paths) {
  const forwards = new Map(paths.map(path => [path, forwardWebSocket(errorServer, path)]));
  return (request, socket, head) => {
    const forward = forwards.get(request.url);
    assert.ok(forward, `a socket this check does not forward: ${request.url}`);
    forward(request, socket, head);
  };
}

function forwardWebSocket(errorServer, path, upstreamPath = path, cookie = fixture.cookie) {
    const upstreamUrl = fixture.base.replace(/^http/, "ws") + upstreamPath;
    return (request, socket, head) => {
        assert.equal(request.url, path);
        const upgrader = new WebSocketServer({ noServer: true });
        upgrader.handleUpgrade(request, socket, head, downstream => {
            const upstream = new WebSocket(upstreamUrl, { headers: { cookie } });
            const pending = [];
            let upstreamOpen = false;
            upstream.on("open", () => {
                if (downstream.readyState !== WebSocket.OPEN) {
                    upstream.terminate();
                    return;
                }
                upstreamOpen = true;
                for (const { payload, isBinary } of pending.splice(0)) upstream.send(payload, { binary: isBinary });
            });
            // `ws` infers text vs. binary framing from the JS type of the
            // value passed to `.send()`, not from the frame it was received
            // as - forwarding a `Buffer` verbatim (its default message type)
            // re-frames every text message as binary, which the browser's
            // `WebSocket.onmessage` then hands back as a Blob, not a string.
            // `isBinary` on the source event says which framing to preserve.
            downstream.on("message", (message, isBinary) => {
                const payload = isBinary ? message : message.toString();
                if (upstreamOpen) upstream.send(payload, { binary: isBinary });
                else pending.push({ payload, isBinary });
            });
            upstream.on("message", (message, isBinary) => {
                downstream.send(isBinary ? message : message.toString(), { binary: isBinary });
            });
            // Terminate rather than close: a graceful close waits for the server's reply, and `ws`
            // gives up on a missing reply only after 30 seconds, which kept every script that
            // proxies a socket running that long after its check had finished.
            // If the page leaves during the handshake, the open handler closes the upstream socket.
            downstream.on("close", () => {
                if (upstream.readyState !== WebSocket.CONNECTING) upstream.terminate();
            });
            upstream.on("close", () => downstream.close());
            downstream.on("error", error => errorServer.emit("error", error));
            upstream.on("error", error => errorServer.emit("error", error));
        });
    };
}

async function checkBrowser(server, check) {
  assert.ok(fixture, "Run npm run test:hydration: Rust supplies the real rendered pages and inspection routes");
  const failures = [];
  let rejectFailure;
  const failure = new Promise((_, reject) => (rejectFailure = reject));
  const fail = (error) => {
    failures.push(error);
    if (failures.length === 1) console.error(error.stack ?? error);
    rejectFailure(error);
  };
  server.on("error", fail);
  let browser;
  try {
    await Promise.race([new Promise(resolve => server.listen(0, "127.0.0.1", resolve)), failure]);
    // The run's shared Chrome (browser_server.cjs), or one of its own for a check run by itself. Closing a
    // connected browser closes only what this check opened.
    const shared = fixture.browser_endpoint;
    browser = await (shared ? chromium.connect(shared) : chromium.launch(launchOptions()));
    const context = await browser.newContext();
    // Copy-to-clipboard buttons in Developer Mode need this to be readable
    // back for verification; harmless for checks that never touch it.
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    context.on("page", tab => {
      tab.on("pageerror", fail);
      tab.on("console", message => {
        if (message.type() === "error") fail(new Error(`Browser console: ${message.text()}`));
      });
      const answeredOk = new WeakSet();
      tab.on("response", response => {
        if (response.ok()) answeredOk.add(response.request());
        if (response.status() >= 400) fail(new Error(`HTTP ${response.status()}: ${response.url()}`));
      });
      tab.on("requestfailed", request => {
        const error = request.failure().errorText;
        // Readiness reloads the page as soon as fetch receives its successful
        // headers. Chrome can report that already-successful request as aborted.
        if (error === "net::ERR_ABORTED" && answeredOk.has(request)) return;
        fail(new Error(`${error}: ${request.url()}`));
      });
    });
    const tab = await context.newPage();
    // Negative checks prove each browser failure channel fails the command.
    if (process.env.CAIRNWORLD_INJECT_BROWSER_ERROR) {
      await tab.addInitScript(kind => {
        if (kind === "exception") throw new Error("injected browser failure");
        if (kind === "console") console.error("injected browser console failure");
        if (kind === "resource") fetch("/injected-missing-resource");
      }, process.env.CAIRNWORLD_INJECT_BROWSER_ERROR);
    }
    // A failing check is reported here, before the browser closes: closing makes every Playwright wait
    // still in flight reject, and Node would report one of those instead of the failure.
    await Promise.race([check(tab, server.address().port).catch(fail), failure]);
    assert.deepEqual(failures, []);
  } finally {
    await browser?.close();
    if (server.listening) {
      await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
    }
  }
}

// A request that is on its way when the page navigates away is never reported as finished or failed, so a check that
// waits for its requests to end would wait for ever. Call `release` for each of `pending` when the main frame navigates.
function releaseOnNavigation(tab, pending, release) {
  tab.on("framenavigated", frame => {
    if (frame === tab.mainFrame()) [...pending].forEach(release);
  });
}

module.exports = { fixture, launchOptions, forward, forwardWebSocket, forwardWebSockets, checkBrowser, releaseOnNavigation };
