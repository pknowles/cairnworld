const assert = require("node:assert/strict");
const fs = require("node:fs");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser, releaseOnNavigation } = require("./browser_check.cjs");

// The graph in a browser on a very long history: a baseline of 10,000 chats and one of CAIRNWORLD_GRAPH_SCALE_CHATS, both
// built by the fixture. On each, chats made while the reader follows the bottom appear; a hundred windows traversed up
// and the way back down are one request each and keep the page's elements and heap from growing; chats made while the
// reader is deep in the history move nothing they are reading; a link to a chat anywhere is one request; then, for a
// minute, up to ten chats a second are made while the reader scrolls, reads and follows links, with never two window
// requests at once, what is read staying put and the newest chat shown at the end; and none of it asks for the agent
// list. Those pass or fail. Times are a benchmark (coding_standards.md): the large history's average
// and maximum are compared with the baseline's, large ratios are flagged and nothing fails on a time. The report goes to
// stdout and target/tmp/graph_scale_browser.txt. The page shell and the inspection routes are the real server's; the
// player-chat socket is a fake that only says the player can act, as in check_chat_graph.cjs. Keep the machine awake.
assert.ok(fixture.scale_graph, "Run with CAIRNWORLD_GRAPH_SCALE_CHATS set: the fixture builds the long histories");
const WINDOWS = 100;
const LIVE_SECONDS = 60;
const LIVE_CHATS_PER_SECOND = 10;
// Reported, never flagged: the history measured second reads more slowly while chats are made whatever its size (2.0
// and 3.2 times on average between two histories of 10,000 chats), for a reason not yet known.
const REPORTED_ONLY = "a window while chats are made";
// As in src/store/graph_acceptance.rs.
const AVERAGE_RATIO_LIMIT = 2;
const MAXIMUM_RATIO_LIMIT = 3;
// The history the page is on.
let scale = fixture.scale_graph[0];

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: scale.world_id, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  const inspectPath = `/world/${scale.world_id}/inspect/events`;
  if (request.url === inspectPath) return forwardWebSocket(server, inspectPath)(request, socket, head);
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

// Runs in the page before it loads: what the stages read back from it. It names nothing outside itself.
function installProbes() {
  const OriginalWebSocket = window.WebSocket;
  window.__inspectMessages = [];
  window.WebSocket = class extends OriginalWebSocket {
    constructor(url, protocols) {
      super(url, protocols);
      if (String(url).includes("/inspect/events")) this.addEventListener("message", event => window.__inspectMessages.push(event.data));
    }
  };
  // Scrolls the pane to an end and says how long the page took to show the window that follows: from the scroll to the
  // first frame in which the chats on the page are not the ones that were.
  window.__scrollAndWait = end => new Promise((resolve, reject) => {
    const pane = document.querySelector("[data-chat-graph-scroll]");
    const signature = () => { const labels = document.querySelectorAll("[data-chat]"); return `${labels[0]?.dataset.chat}-${labels[labels.length - 1]?.dataset.chat}-${labels.length}`; };
    const before = signature();
    const started = performance.now();
    pane.scrollTop = end === "top" ? 0 : pane.scrollHeight;
    // Far longer than any window takes: a page that has stopped loading says where it is.
    const poll = () => {
      if (signature() !== before) return resolve(performance.now() - started);
      if (performance.now() - started < 15000) return requestAnimationFrame(poll);
      const requests = performance.getEntriesByType("resource").filter(entry => entry.name.includes("/inspect/chats") && entry.startTime >= started);
      reject(new Error(`scrolling to the ${end} loaded nothing in 15 s: rows ${before}, scrollTop ${pane.scrollTop} of ${pane.scrollHeight}, "${document.querySelector('aside [role="status"]')?.textContent}", ${requests.length} window requests since, the last ${requests.slice(-5).map(entry => entry.name.split("?")[1]).join(" ")}`));
    };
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
    if (path(request).endsWith("/inspect/chats")) { run.requests.push(new URL(request.url()).search); run.inflight.add(request); run.together = Math.max(run.together, run.inflight.size); }
    if (path(request).endsWith("/inspect/agents")) run.agentReads++;
  });
  run.tab.on("requestfinished", done);
  run.tab.on("requestfailed", done);
  releaseOnNavigation(run.tab, run.inflight, done);
}

async function preparePage(tab, port) {
  const run = { tab, base: `http://127.0.0.1:${port}/`, suspensions: [], requests: [], inflight: new Set(), together: 0, idle: null, agentReads: 0 };
  watchForSuspension(run);
  await tab.addInitScript(installProbes);
  run.cdp = await tab.context().newCDPSession(tab);
  watchRequests(run);
  return run;
}

async function openHistory(run) {
  run.previous = scale.newest;
  await run.tab.goto(`${run.base}?inspect=chats`);
  await run.tab.locator("[data-chat]").first().waitFor();
  await settled(run);
}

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

// Runs one update of the page, which is over when the page is still.
async function update(run, work) {
  const result = await work();
  await settled(run);
  return result;
}

const elements = run => run.tab.evaluate(() => document.querySelectorAll("[data-chat-graph] *").length);

async function makeChat(run, sources) {
  const response = await fetch(`${fixture.base}/browser/gm_chat_in`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ world_id: scale.world_id, sources }) });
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
  return `drawing ${box(document.querySelector("[data-chat-graph] svg"))}, label ${box(document.querySelector(`[data-chat="${chat}"]`))}, pane ${box(document.querySelector("[data-chat-graph-scroll]"))}`;
}, String(chat));

async function appears(run, chat) {
  await run.tab.locator(`[data-chat="${chat}"]`).waitFor().catch(async error => {
    throw new Error(`chat ${chat} did not appear: ${await describeSizes(run, chat)}\n${error.message}`);
  });
}

// 1. Following the bottom: chats made while the reader is at the newest chats appear, and the pane stays at the bottom.
async function followTheBottom(run) {
  const appearing = [];
  for (let number = 0; number < 12; number++) {
    run.previous = await update(run, async () => {
      const made = await makeChat(run, [run.previous]);
      const started = performance.now();
      await appears(run, made);
      appearing.push(performance.now() - started);
      return made;
    });
  }
  assert.ok(await run.tab.evaluate(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); return pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; }), "a pane at the bottom follows the chats made");
  return appearing;
}

// 2. A hundred windows up, then down to the newest chat again: each costs the same and nothing grows.
async function scrollWindows(run) {
  const up = [];
  const sizes = [];
  const heaps = [];
  run.requests = [];
  for (let step = 1; step <= WINDOWS; step++) {
    up.push(await update(run, () => run.tab.evaluate(() => window.__scrollAndWait("top"))));
    sizes.push(await elements(run));
    if (step === 20 || step === WINDOWS) heaps.push(await heap(run));
  }
  assert.equal(run.requests.length, WINDOWS, "one request for each window");
  const down = [];
  const downSizes = [];
  // The window grew to its size on the way up, so the way back is shorter.
  const newestDrawn = () => run.tab.evaluate(newest => document.querySelector(`[data-chat="${newest}"]`) !== null, String(run.previous));
  while (!(await newestDrawn())) {
    down.push(await update(run, () => run.tab.evaluate(() => window.__scrollAndWait("bottom"))));
    downSizes.push(await elements(run));
  }
  assert.ok(down.length <= WINDOWS, `the way back is no longer than the way up: ${down.length} windows`);
  assert.equal(run.requests.length, WINDOWS + down.length, "and one request for each window going back");
  console.log(`${scale.count} chats: graph elements ${Math.min(...sizes)} to ${Math.max(...sizes)} going up, ${Math.min(...downSizes)} to ${Math.max(...downSizes)} going down; heap ${(heaps[0] / 1e6).toFixed(1)} MB after 20 windows, ${(heaps[1] / 1e6).toFixed(1)} MB after ${WINDOWS}`);
  const plateau = values => Math.max(...values.slice(-50)) <= Math.max(...values.slice(5, 15)) * 1.15;
  assert.ok(Math.max(...sizes, ...downSizes) < 10000, "the graph's elements stay under 10,000");
  assert.ok(plateau(sizes) && plateau(downSizes), `the graph's elements stop growing: ${sizes.slice(-5)} and ${downSizes.slice(-5)}`);
  assert.ok(heaps[1] <= heaps[0] * 1.5 + 2e6, `the heap stops growing: ${heaps}`);
  return up.concat(down);
}

// The first chat label at least partly on screen, and how far below the pane's top it is.
const firstLabel = run => run.tab.evaluate(() => {
  const pane = document.querySelector("[data-chat-graph-scroll]");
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
  return label ? label.getBoundingClientRect().top - document.querySelector("[data-chat-graph-scroll]").getBoundingClientRect().top - anchor.offset : null;
}, anchor);

const changesHeard = run => run.tab.evaluate(() => window.__inspectMessages.filter(message => message.includes("data_changed")).length);

// 3. Chats made while the reader is deep in the history move nothing of what they are reading.
async function readDeep(run) {
  const anchor = await firstLabel(run);
  for (let number = 0; number < 10; number++) {
    const heard = await changesHeard(run);
    run.previous = await update(run, async () => {
      const made = await makeChat(run, [run.previous]);
      await run.tab.waitForFunction(count => window.__inspectMessages.filter(message => message.includes("data_changed")).length > count, heard);
      return made;
    });
    const offset = await movedFrom(run, anchor);
    assert.ok(offset !== null && Math.abs(offset) <= 2, `what the reader reads moved by ${offset}px when a chat was made`);
  }
}

// 4. A link to a chat anywhere is one request, and shows it. The times include the page loading.
async function openLinks(run) {
  const jumps = [];
  // From the page's own first read to the chat drawn: what the graph takes once the page's code is running.
  const afterRead = [];
  for (const [label, target] of [["middle", scale.middle], ["oldest", scale.oldest]]) {
    run.requests = [];
    const started = performance.now();
    await run.tab.goto(`${run.base}?inspect=chats&chat=${target}`);
    const drawn = await run.tab.waitForFunction(chat => {
      const read = performance.getEntriesByType("resource").find(entry => entry.name.includes("/inspect/chats"));
      return document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2") && read ? performance.now() - read.startTime : false;
    }, String(target));
    afterRead.push(await drawn.jsonValue());
    jumps.push(performance.now() - started);
    await settled(run);
    assert.ok(run.requests[0].includes(`around=${target}`) && run.requests.slice(1).every(search => search.includes("from=")), `a link to the ${label} chat is one request around it: ${run.requests}`);
  }
  return { jumps, afterRead };
}

// What the steady chat number `made` continues, given the newest ones, oldest first: mostly the newest, sometimes
// nothing, a merge of two, or a fork of a chat far back, whose long line crosses every window after it.
function steadySources(made, recent) {
  const latest = recent[recent.length - 1];
  if (made % 10 === 9) return [];
  if (made % 7 === 6 && recent.length > 3) return [latest, recent[recent.length - 4]];
  return [made % 5 === 4 ? scale.middle : latest];
}

// Makes chats at a steady rate, or as fast as the machine can make them if that is slower, until told to stop.
// Resolves with the newest chat made and the time each took.
function makeChatsSteadily(run) {
  let stop = false;
  const done = (async () => {
    const recent = [run.previous];
    const started = performance.now();
    let made = 0;
    const times = [];
    while (!stop) {
      const before = performance.now();
      recent.push(await makeChat(run, steadySources(made, recent)));
      times.push(performance.now() - before);
      if (recent.length > 8) recent.shift();
      made++;
      await new Promise(resolve => setTimeout(resolve, Math.max(0, started + made * 1000 / LIVE_CHATS_PER_SECOND - performance.now())));
    }
    return { newest: recent[recent.length - 1], made, times, seconds: (performance.now() - started) / 1000 };
  })();
  return () => { stop = true; return done; };
}

const twoFrames = run => run.tab.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));

// 5. A minute of chats made steadily while the reader scrolls up and down, reads in place and follows links. Resolves
// with the time of each window read while scrolling and of each chat made meanwhile.
async function readWhileChatsAreMade(run) {
  await openHistory(run);
  run.together = 0;
  const finish = makeChatsSteadily(run);
  const started = performance.now();
  const windows = [];
  const heaps = [];
  for (let round = 0; performance.now() - started < LIVE_SECONDS * 1000; round++) {
    for (let step = 0; step < 4; step++) windows.push(await run.tab.evaluate(() => window.__scrollAndWait("top")));
    // Reading in place while chats are made: nothing moves.
    await run.tab.evaluate(() => { document.querySelector("[data-chat-graph-scroll]").scrollTop += 600; });
    await twoFrames(run);
    const anchor = await firstLabel(run);
    await new Promise(resolve => setTimeout(resolve, 2000));
    const offset = await movedFrom(run, anchor);
    assert.ok(offset !== null && Math.abs(offset) <= 2, `round ${round}: what the reader reads moved by ${offset}px while chats were made`);
    for (let step = 0; step < 2; step++) windows.push(await run.tab.evaluate(() => window.__scrollAndWait("bottom")));
    // What a page holds after following, scrolling and reading in place while chats were made.
    heaps.push(await heap(run));
    const target = round % 2 === 0 ? scale.oldest : scale.middle;
    await run.tab.goto(`${run.base}?inspect=chats&chat=${target}`);
    await run.tab.waitForFunction(chat => document.querySelector(`[data-chat="${chat}"]`)?.className.includes("ring-2"), String(target));
    // Back to the newest chats, which the page then follows as they are made.
    await run.tab.goto(`${run.base}?inspect=chats`);
    await run.tab.locator("[data-chat]").first().waitFor();
    await twoFrames(run);
    const newestShown = () => run.tab.evaluate(() => { const labels = document.querySelectorAll("[data-chat]"); return Number(labels[labels.length - 1].dataset.chat); });
    const before = await newestShown();
    await run.tab.waitForFunction(before => { const labels = document.querySelectorAll("[data-chat]"); return Number(labels[labels.length - 1].dataset.chat) > before; }, before);
    await run.tab.waitForFunction(() => { const pane = document.querySelector("[data-chat-graph-scroll]"); return pane.scrollHeight - pane.scrollTop - pane.clientHeight <= 24; });
  }
  const { newest, made, times, seconds } = await finish();
  await appears(run, newest);
  await settled(run);
  run.previous = newest;
  assert.equal(run.together, 1, "never two window requests at once");
  assert.ok(await elements(run) < 10000);
  assert.ok(Math.max(...heaps) <= heaps[0] * 1.5 + 2e6, `the heap stays bounded while chats are made: ${heaps}`);
  console.log(`${scale.count} chats: ${made} chats made in ${seconds.toFixed(0)} s while reading, ${windows.length} windows scrolled`);
  return { windows, creations: times };
}

// The average and maximum of `after` against `before`, flagged if either ratio is over its limit.
function compare(what, before, after, flags) {
  const summary = samples => [samples.reduce((total, sample) => total + sample, 0) / samples.length, Math.max(...samples)];
  const [beforeAverage, beforeMaximum] = summary(before);
  const [afterAverage, afterMaximum] = summary(after);
  const average = afterAverage / beforeAverage;
  const maximum = afterMaximum / beforeMaximum;
  const flagged = average > AVERAGE_RATIO_LIMIT || maximum > MAXIMUM_RATIO_LIMIT;
  const line = `${what}: average ${beforeAverage.toFixed(1)} to ${afterAverage.toFixed(1)} ms (x${average.toFixed(2)}), maximum ${beforeMaximum.toFixed(1)} to ${afterMaximum.toFixed(1)} ms (x${maximum.toFixed(2)})`;
  if (flagged) flags.push(line);
  return `BENCHMARK ${flagged ? "FLAGGED" : "ok"} ${line}`;
}

checkBrowser(server, async (tab, port) => {
  const run = await preparePage(tab, port);
  const measured = [];
  for (const history of fixture.scale_graph) {
    scale = history;
    await openHistory(run);
    const times = { "a new chat appearing at the bottom": await followTheBottom(run), "a window while scrolling": await scrollWindows(run) };
    await readDeep(run);
    const links = await openLinks(run);
    times["a link to a chat, with the page load"] = links.jumps;
    times["a link to a chat, from the page's first read"] = links.afterRead;
    const live = await readWhileChatsAreMade(run);
    times["a window while chats are made"] = live.windows;
    times["making a chat while the reader reads"] = live.creations;
    measured.push({ count: scale.count, times });
  }
  assert.equal(run.agentReads, 0, "the graph reads no agent list, however long the history");
  const [baseline, large] = measured;
  const flags = [];
  const report = Object.keys(large.times).map(what => {
    const line = compare(`${what}, ${large.count} against ${baseline.count} chats`, baseline.times[what], large.times[what], what === REPORTED_ONLY ? [] : flags);
    return what === REPORTED_ONLY ? line.replace(/^BENCHMARK \S+/, "BENCHMARK reported only,") : line;
  });
  if (run.suspensions.length > 0) flags.push(`INVALID RUN: the machine was suspended (gaps of ${run.suspensions.join(", ")}), so the times mean nothing: run again with it awake`);
  report.push(`BENCHMARK RESULT: ${flags.length} flagged`, ...flags.map(flag => `BENCHMARK FLAGGED ${flag}`));
  console.log(report.join("\n"));
  fs.writeFileSync("target/tmp/graph_scale_browser.txt", report.join("\n") + "\n");
});
