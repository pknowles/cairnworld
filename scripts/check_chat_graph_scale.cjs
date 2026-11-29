const assert = require("node:assert/strict");
const fs = require("node:fs");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser, releaseOnNavigation } = require("./browser_check.cjs");

// The graph in a browser on a very long history (CAIRNWORLD_GRAPH_SCALE_CHATS chats, built by the fixture): chats made
// while the reader follows the bottom appear quickly; a hundred windows traversed up and a hundred down each cost the
// same and keep the page's elements and heap from growing; chats made while the reader is deep in the history move
// nothing they are reading; a link to a chat anywhere is one request; and none of it asks for the agent list. Each update
// is timed, and the browser's tasks over 50 ms are matched to the updates they fall in: a page doing its work too slowly
// makes most updates contain one, while a busy machine making the browser wait stalls one now and then, so at most one
// update in ten of each kind may. The numbers go to target/tmp/graph_scale_browser.txt. The page shell and the
// inspection routes are the real server's; the player-chat socket is a fake that only says the player can act, as in
// check_chat_graph.cjs. Keep the machine awake while it runs.
const scale = fixture.scale_graph;
assert.ok(scale, "Run with CAIRNWORLD_GRAPH_SCALE_CHATS set: the fixture builds the long history");
const world = scale.world_id;
const inspectPath = `/world/${world}/inspect/events`;
const WINDOWS = 100;

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: world, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  if (request.url === inspectPath) return forwardWebSocket(server, inspectPath)(request, socket, head);
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

const percentile = (samples, fraction) => [...samples].sort((a, b) => a - b)[Math.round((samples.length - 1) * fraction)];

// Runs in the page before it loads: what the stages read back from it. It names nothing outside itself.
function installProbes() {
  const OriginalWebSocket = window.WebSocket;
  window.__inspectMessages = [];
  window.__heardAt = [];
  window.__drawnAt = {};
  window.__longTasks = [];
  new PerformanceObserver(list => { for (const entry of list.getEntries()) window.__longTasks.push([entry.startTime, entry.startTime + entry.duration]); }).observe({ entryTypes: ["longtask"] });
  new MutationObserver(() => { for (const label of document.querySelectorAll("[data-chat]")) window.__drawnAt[label.dataset.chat] ??= performance.now(); }).observe(document, { childList: true, subtree: true });
  window.WebSocket = class extends OriginalWebSocket {
    constructor(url, protocols) {
      super(url, protocols);
      if (String(url).includes("/inspect/events")) this.addEventListener("message", event => { window.__inspectMessages.push(event.data); window.__heardAt.push(performance.now()); });
    }
  };
  // Scrolls the pane to an end and says how long the page took to show the window that follows: from the scroll to the
  // first frame in which the chats on the page are not the ones that were.
  window.__scrollAndWait = end => new Promise(resolve => {
    const pane = document.querySelector("aside");
    const signature = () => { const labels = document.querySelectorAll("[data-chat]"); return `${labels[0]?.dataset.chat}-${labels[labels.length - 1]?.dataset.chat}-${labels.length}`; };
    const before = signature();
    const started = performance.now();
    pane.scrollTop = end === "top" ? 0 : pane.scrollHeight;
    const poll = () => { if (signature() !== before) resolve(performance.now() - started); else requestAnimationFrame(poll); };
    requestAnimationFrame(poll);
  });
}

// The machine suspending (Modern Standby) stalls a run for seconds, which is not the page's doing: a gap in this timer
// says the run's measurements are not valid.
function watchForSuspension(run) {
  let lastBeat = Date.now();
  setInterval(() => {
    const now = Date.now();
    if (now - lastBeat > 3000) run.suspensions.push(`${((now - lastBeat) / 1000).toFixed(0)} s`);
    lastBeat = now;
  }, 250).unref();
}

// What the page asks the server for: the window reads (so a stage can wait for none to be on their way) and the
// agent list, which grows with the history and which the graph never needs.
function watchRequests(run) {
  const path = request => new URL(request.url()).pathname;
  const done = request => {
    run.inflight.delete(request);
    if (run.inflight.size === 0 && run.idle) { run.idle(); run.idle = null; }
  };
  run.tab.on("request", request => {
    if (path(request).endsWith("/inspect/chats")) { run.requests.push(new URL(request.url()).search); run.inflight.add(request); }
    if (path(request).endsWith("/inspect/agents")) run.agentReads++;
  });
  run.tab.on("requestfinished", done);
  run.tab.on("requestfailed", done);
  releaseOnNavigation(run.tab, run.inflight, done);
}

async function openPage(tab, port) {
  const run = { tab, base: `http://127.0.0.1:${port}/`, report: [], suspensions: [], spans: { following: [], scrolling: [], reading: [] }, requests: [], inflight: new Set(), idle: null, agentReads: 0, previous: scale.newest };
  watchForSuspension(run);
  await tab.addInitScript(installProbes);
  run.cdp = await tab.context().newCDPSession(tab);
  watchRequests(run);
  await tab.goto(`${run.base}?inspect=chats`);
  await tab.waitForFunction(count => document.querySelectorAll("[data-chat]").length === count, 50);
  await settled(run);
  return run;
}

const note = (run, line) => { run.report.push(line); };

// Waits until the page has heard from the server, no window read is on its way, and two frames have been drawn.
async function settled(run) {
  await run.tab.waitForFunction(() => window.__inspectMessages.length > 0);
  for (;;) {
    if (run.inflight.size > 0) await new Promise(resolve => { run.idle = resolve; });
    await run.tab.evaluate(() => new Promise(requestAnimationFrame));
    await run.tab.evaluate(() => new Promise(requestAnimationFrame));
    if (run.inflight.size === 0) return;
  }
}

// Runs one update of the page and records the span of the page's time it took, from its start to the page being still.
async function update(run, kind, work) {
  const started = await run.tab.evaluate(() => performance.now());
  const result = await work();
  await settled(run);
  run.spans[kind].push([started, await run.tab.evaluate(() => performance.now())]);
  return result;
}

const elements = run => run.tab.evaluate(() => document.querySelectorAll("[data-chat-graph] *").length);

async function makeChat(run, sources) {
  const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: world, sources }) });
  assert.equal(response.status, 200);
  return await response.json();
}

async function heap(run) {
  await run.cdp.send("HeapProfiler.collectGarbage");
  return (await run.cdp.send("Runtime.getHeapUsage")).usedSize;
}

// Says how big the drawing, the label and the pane are, since a label with no width is hidden.
const describeSizes = (run, chat) => run.tab.evaluate(chat => {
  const box = element => { const rect = element?.getBoundingClientRect(); return rect ? `${Math.round(rect.width)}x${Math.round(rect.height)}` : "missing"; };
  return `drawing ${box(document.querySelector("[data-chat-graph] svg"))}, label ${box(document.querySelector(`[data-chat="${chat}"]`))}, pane ${box(document.querySelector("aside"))}`;
}, String(chat));

async function appears(run, chat) {
  await run.tab.locator(`[data-chat="${chat}"]`).waitFor().catch(async error => {
    throw new Error(`chat ${chat} did not appear: ${await describeSizes(run, chat)}\n${error.message}`);
  });
}

// Where the page's time went between the server's change message and the chat being drawn.
const timings = (run, chat) => run.tab.evaluate(chat => {
  const request = performance.getEntriesByType("resource").filter(entry => entry.name.includes("/inspect/chats")).pop();
  return { heard: window.__heardAt[window.__heardAt.length - 1], requestStart: request.startTime, responseEnd: request.responseEnd, drawn: window.__drawnAt[chat] };
}, String(chat));

// 1. Following the bottom: chats made while the reader is at the newest chats appear, quickly, and the pane stays at
// the bottom.
async function followTheBottom(run) {
  const appearing = [];
  const breakdown = [];
  for (let number = 0; number < 12; number++) {
    run.previous = await update(run, "following", async () => {
      const made = await makeChat(run, [run.previous]);
      const started = Date.now();
      await appears(run, made);
      appearing.push(Date.now() - started);
      breakdown.push(await timings(run, made));
      return made;
    });
  }
  assert.ok(await run.tab.evaluate(() => { const pane = document.querySelector("aside"); return pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; }), "a pane at the bottom follows the chats made");
  const middle = key => percentile(breakdown.map(key), 0.5).toFixed(0);
  note(run, `one chat made at the bottom, median ms from the change message to: the read request ${middle(part => part.requestStart - part.heard)}, its end ${middle(part => part.responseEnd - part.heard)}, the label drawn ${middle(part => part.drawn - part.heard)}`);
  note(run, `chats made at the bottom of ${scale.count} chats: appeared after p50 ${percentile(appearing, 0.5)} ms, p95 ${percentile(appearing, 0.95)} ms (from the response that made the chat)`);
}

// 2. A hundred windows up, then down to the newest chat again: each costs the same and nothing grows.
async function scrollWindows(run) {
  const up = [];
  const sizes = [];
  const heaps = [];
  run.requests = [];
  for (let step = 1; step <= WINDOWS; step++) {
    up.push(await update(run, "scrolling", () => run.tab.evaluate(() => window.__scrollAndWait("top"))));
    sizes.push(await elements(run));
    if (step === 20 || step === WINDOWS) heaps.push(await heap(run));
  }
  assert.equal(run.requests.length, WINDOWS, "one request for each window");
  const down = [];
  const downSizes = [];
  // The window grew to its size on the way up, so the way back is shorter.
  const newestDrawn = () => run.tab.evaluate(newest => document.querySelector(`[data-chat="${newest}"]`) !== null, String(run.previous));
  while (!(await newestDrawn())) {
    down.push(await update(run, "scrolling", () => run.tab.evaluate(() => window.__scrollAndWait("bottom"))));
    downSizes.push(await elements(run));
  }
  assert.ok(down.length <= WINDOWS, `the way back is no longer than the way up: ${down.length} windows`);
  assert.equal(run.requests.length, WINDOWS + down.length, "and one request for each window going back");
  const visible = up.concat(down);
  note(run, `${WINDOWS} windows up then ${down.length} down on ${scale.count} chats: visible update p50 ${percentile(visible, 0.5).toFixed(0)} ms, p95 ${percentile(visible, 0.95).toFixed(0)} ms, max ${Math.max(...visible).toFixed(0)} ms`);
  note(run, `graph elements: ${Math.min(...sizes)} to ${Math.max(...sizes)} going up, ${Math.min(...downSizes)} to ${Math.max(...downSizes)} going down; heap ${(heaps[0] / 1e6).toFixed(1)} MB after 20 windows, ${(heaps[1] / 1e6).toFixed(1)} MB after ${WINDOWS}`);
  const plateau = values => Math.max(...values.slice(-50)) <= Math.max(...values.slice(5, 15)) * 1.15;
  assert.ok(Math.max(...sizes, ...downSizes) < 10000, "the graph's elements stay under 10,000");
  assert.ok(plateau(sizes) && plateau(downSizes), `the graph's elements stop growing: ${sizes.slice(-5)} and ${downSizes.slice(-5)}`);
  assert.ok(heaps[1] <= heaps[0] * 1.5 + 2e6, `the heap stops growing: ${heaps}`);
  assert.ok(percentile(visible, 0.95) < 200, `p95 of a visible update is over the 200 ms budget: ${percentile(visible, 0.95)}`);
}

// The first chat label at least partly on screen, and how far below the pane's top it is.
const firstLabel = run => run.tab.evaluate(() => {
  const pane = document.querySelector("aside");
  const top = pane.getBoundingClientRect().top;
  for (const label of document.querySelectorAll("[data-chat]")) {
    const offset = label.getBoundingClientRect().top - top;
    if (offset + 24 > 0) return { chat: label.dataset.chat, offset };
  }
  throw new Error("no chat label is on screen");
});

// How far the anchor label has moved from where it was.
const movedFrom = (run, anchor) => run.tab.evaluate(anchor => {
  const label = document.querySelector(`[data-chat="${anchor.chat}"]`);
  return label ? label.getBoundingClientRect().top - document.querySelector("aside").getBoundingClientRect().top - anchor.offset : null;
}, anchor);

const changesHeard = run => run.tab.evaluate(() => window.__inspectMessages.filter(message => message.includes("data_changed")).length);

// 3. Chats made while the reader is deep in the history move nothing of what they are reading.
async function readDeep(run) {
  const anchor = await firstLabel(run);
  const placed = [];
  for (let number = 0; number < 10; number++) {
    const heard = await changesHeard(run);
    run.previous = await update(run, "reading", async () => {
      const made = await makeChat(run, [run.previous]);
      await run.tab.waitForFunction(count => window.__inspectMessages.filter(message => message.includes("data_changed")).length > count, heard);
      return made;
    });
    const offset = await movedFrom(run, anchor);
    assert.ok(offset !== null && Math.abs(offset) <= 2, `what the reader reads moved by ${offset}px when a chat was made`);
    placed.push(offset);
  }
  note(run, `10 chats made while reading deep in the history: what was on screen moved at most ${Math.max(...placed.map(Math.abs))} px`);
}

// The browser's tasks over 50 ms, matched to the updates they fall in: how many updates of each kind contain one.
async function stalledUpdates(run) {
  const longTasks = await run.tab.evaluate(() => window.__longTasks);
  const stalled = {};
  for (const [kind, spans] of Object.entries(run.spans)) {
    const hit = spans.filter(([from, to]) => longTasks.some(([start, end]) => start < to && end > from));
    stalled[kind] = { hit: hit.length, of: spans.length };
    note(run, `updates of the kind "${kind}" containing a browser task over 50 ms: ${hit.length} of ${spans.length}`);
  }
  return stalled;
}

// 4. A link to a chat anywhere is one request, and shows it.
async function openLinks(run) {
  const jumps = [];
  for (const [label, target] of [["middle", scale.middle], ["oldest", scale.oldest]]) {
    run.requests = [];
    const started = Date.now();
    await run.tab.goto(`${run.base}?inspect=chats&chat=${target}`);
    await run.tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(target));
    jumps.push(`${label} ${Date.now() - started} ms`);
    await settled(run);
    assert.ok(run.requests[0].includes(`around=${target}`) && run.requests.slice(1).every(search => search.includes("from=")), `a link to the ${label} chat is one request around it: ${run.requests}`);
  }
  note(run, `a link to a chat in the middle and at the oldest of ${scale.count}: ${jumps.join(", ")} from the navigation, including the page loading`);
}

// At most one update in ten of each kind may contain a browser task over 50 ms: that is a stall of the browser, where a
// page working too slowly has one in most updates.
function judge(run, stalled) {
  note(run, `agent list reads by the graph: ${run.agentReads}`);
  fs.writeFileSync("target/tmp/graph_scale_browser.txt", run.report.join("\n") + "\n");
  assert.equal(run.suspensions.length, 0, `the machine was suspended during the run (gaps of ${run.suspensions.join(", ")}), so its timings mean nothing: run again with the machine awake`);
  assert.equal(run.agentReads, 0, "the graph reads no agent list, however long the history");
  for (const [kind, { hit, of }] of Object.entries(stalled)) {
    assert.ok(hit * 10 <= of, `a browser task over 50 ms in ${hit} of ${of} updates of the kind "${kind}": the page is working too slowly`);
  }
}

checkBrowser(server, async (tab, port) => {
  const run = await openPage(tab, port);
  await followTheBottom(run);
  await scrollWindows(run);
  await readDeep(run);
  const stalled = await stalledUpdates(run);
  await openLinks(run);
  judge(run, stalled);
});
