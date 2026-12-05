const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const { WebSocketServer } = require("ws");
const { fixture, forward, forwardWebSocket, checkBrowser, releaseOnNavigation } = require("./browser_check.cjs");

// The page shell and the inspection routes are the real server's. The player-chat socket is a fake that only
// says the player can act, as in check_chat_graph.cjs; the history list does not use it.
const chatPath = `/world/${fixture.world_id}/characters/2/ws`;
const inspectPath = `/world/${fixture.world_id}/inspect/events`;

const server = createServer((request, response) => {
  const data = new URL(request.url, "http://localhost").pathname === "/" ? { world_id: fixture.world_id, developer_mode: true, history: [] } : undefined;
  forward(request, response, data ? "/browser/render" : request.url, data)
    .catch(error => server.emit("error", error));
});
const chatSockets = new WebSocketServer({ noServer: true });
server.on("upgrade", (request, socket, head) => {
  if (request.url === inspectPath) {
    return forwardWebSocket(server, inspectPath)(request, socket, head);
  }
  assert.equal(request.url, chatPath);
  chatSockets.handleUpgrade(request, socket, head, connection => chatSockets.emit("connection", connection));
});
chatSockets.on("connection", socket => {
  socket.on("error", error => server.emit("error", error));
  socket.send(JSON.stringify({ type: "can_act", value: true }));
});

// The fixture's long chat holds "history line 1" to "history line 130", more than the pages the pane loads at
// a time. Opened at line 70, scrolling up reaches line 1 and scrolling down reaches line 130, with every line
// shown once and in order, and the rows already on screen stay where they were when rows are added above.
const ROWS = "aside li[id^=history-entry-]";
const lines = tab => tab.locator(ROWS).evaluateAll(rows => rows.flatMap(row => {
  const line = /history line (\d+)/.exec(row.innerText);
  return line ? [Number(line[1])] : [];
}));

// One real inference in the long chat, which ends by adding its reply to the chat and announcing the change.
async function replyInLongChat() {
  const post = async (route, body) => {
    const response = await fetch(`${fixture.base}/browser/inference/${route}`, {
      method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ agent_id: fixture.long_agent_id, chat_turn_id: fixture.live_chat_turn_id, ...body }),
    });
    assert.equal(response.status, 200);
    return response;
  };
  const inference_id = await (await post("start", {})).json();
  await post("finish", { inference_id, content: "Live reply." });
}

// Changes made faster than the list can read them must not stop scrolling from loading: here each read after a change
// is given to the page only after another change has been made and the page told of it, so one is always waiting.
async function pagesLoadWhileChangesKeepComing(tab, port, middle) {
  let changes = 0;
  tab.on("websocket", socket => socket.on("framereceived", frame => { if (String(frame.payload).includes("data_changed")) changes++; }));
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${middle}`);
  await tab.locator(`#history-entry-${middle}`).waitFor();
  const nextFrame = () => tab.evaluate(() => new Promise(requestAnimationFrame));
  const change = async () => {
    const before = changes;
    await replyInLongChat();
    while (changes === before) await nextFrame();
  };
  const reread = url => /\/inspect\/history\/linear\?chat=/.test(url.href);
  let coming = true;
  const held = new Set();
  const overtaken = route => {
    if (!coming) return route.continue();
    const answered = (async () => {
      const response = await route.fetch();
      await change();
      await route.fulfill({ response });
    })().finally(() => held.delete(answered));
    held.add(answered);
    return answered;
  };
  await tab.route(reread, overtaken);
  await change();
  for (let page = 1; page <= 3; page++) {
    const before = (await lines(tab))[0];
    await tab.locator("aside").first().evaluate(element => { element.scrollTop = 0; });
    const deadline = Date.now() + 8000;
    while (!((await lines(tab))[0] < before)) {
      assert.ok(Date.now() < deadline, `scrolling to the top loaded nothing while changes kept coming (page ${page}, from line ${before})`);
      await nextFrame();
    }
    if ((await lines(tab))[0] === 1) break;
  }
  coming = false;
  // The page is not left while a held reply is still being made.
  while (held.size > 0) await Promise.all(held);
  await tab.unroute(reread, overtaken);
}

// The page requests the list makes, and when none is on its way.
const earlierPage = /\/inspect\/history\/linear\?after=/;
const pageRequests = [];
const inflight = new Set();
let idle = null;
const done = request => {
  inflight.delete(request);
  if (inflight.size === 0 && idle) {
    idle();
    idle = null;
  }
};

checkBrowser(server, async (tab, port) => {
  tab.on("request", request => {
    if (earlierPage.test(request.url())) {
      inflight.add(request);
      pageRequests.push(request.url());
    }
  });
  tab.on("requestfinished", done);
  tab.on("requestfailed", done);
  releaseOnNavigation(tab, inflight, done);
  // Nothing is left to load by itself: no page request is on its way, and none started in the two frames after the
  // last one ended, which is when an intersection of the list's end with the pane is reported.
  const settled = async () => {
    for (;;) {
      if (inflight.size > 0) await new Promise(resolve => { idle = resolve; });
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      await tab.evaluate(() => new Promise(requestAnimationFrame));
      if (inflight.size === 0) return;
    }
  };
  const middle = fixture.long_message_ids[69];
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${middle}`);
  const row = tab.locator(`#history-entry-${middle}`);
  await row.waitFor();

  // The deep-linked entry is brought into view and is the first row, so everything earlier is still to load.
  assert.equal((await lines(tab))[0], 70, "the window opens at the entry");
  const offsetOf = () => row.evaluate(element => element.getBoundingClientRect().top - element.closest("aside").getBoundingClientRect().top);
  const opened = await offsetOf();
  assert.ok(opened >= -1 && opened < 200, `the entry is on screen when opened, at ${opened}px`);

  // Scrolling to the top loads the page above, which keeps the row that was on screen where it was. The
  // request is held until the row has been measured, so the measurement is of the row before any rows arrive.
  const aside = tab.locator("aside").first();
  let count = await tab.locator(ROWS).count();
  let hold;
  const requested = new Promise(resolve => { hold = resolve; });
  await tab.route(earlierPage, route => {
    if (hold) {
      hold(route);
      hold = null;
    } else {
      route.continue();
    }
  });
  await aside.evaluate(element => { element.scrollTop = 0; });
  const held = await requested;
  const before = await offsetOf();
  await held.continue();
  await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  const after = await offsetOf();
  assert.ok(Math.abs(after - before) <= 2, `rows added above leave what was on screen where it was: ${before}px before, ${after}px after`);

  // Keep scrolling to the top until the first line is there.
  while ((await lines(tab))[0] !== 1) {
    count = await tab.locator(ROWS).count();
    await aside.evaluate(element => { element.scrollTop = 0; });
    await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  }
  // And down to the bottom until the last.
  while ((await lines(tab)).at(-1) !== 130) {
    count = await tab.locator(ROWS).count();
    await aside.evaluate(element => { element.scrollTop = element.scrollHeight; });
    await tab.waitForFunction(({ selector, count }) => document.querySelectorAll(selector).length > count, { selector: ROWS, count });
  }

  const all = await lines(tab);
  assert.deepEqual(all, Array.from({ length: 130 }, (_, index) => index + 1), "every line is shown once, in order");

  // A change in the world while the developer reads adds to the end of what is loaded and moves nothing: the
  // pages already loaded stay, and the row at the top of the screen stays where it was.
  const lastId = fixture.long_message_ids[129];
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${lastId}`);
  await tab.locator(`#history-entry-${lastId}`).waitFor();
  // Opened at the last entry the list is one row, which does not fill the pane, so the pane loads the page above by
  // itself; what the page does after that is only measured once nothing is left to load.
  await settled();
  pageRequests.length = 0;
  await aside.evaluate(element => { element.scrollTop = 0; });
  await settled();
  const loaded = await lines(tab);
  const requestsAtSnapshot = pageRequests.length;
  assert.ok(loaded[0] > 1 && loaded.at(-1) === 130, "a page above the opened entry is loaded");
  const topRow = tab.locator(`#history-entry-${fixture.long_message_ids[loaded[0] - 1]}`);
  const placedAt = () => topRow.evaluate(element => element.getBoundingClientRect().top - element.closest("aside").getBoundingClientRect().top);
  const placed = await placedAt();
  await replyInLongChat();
  await aside.getByText("Live reply.", { exact: true }).waitFor();
  const reached = await lines(tab);
  assert.deepEqual(reached.slice(0, loaded.length), loaded, `what was loaded is still there, in order (page requests: ${requestsAtSnapshot} at the snapshot, ${pageRequests.length} after; loaded ${loaded[0]}-${loaded.at(-1)}, reached ${reached[0]}-${reached.at(-1)})`);
  assert.ok(Math.abs(await placedAt() - placed) <= 2, "the row at the top of the screen stayed where it was");

  await pagesLoadWhileChangesKeepComing(tab, port, middle);

  // A page that arrives after the developer has moved on to another view is dropped without touching the
  // list that is gone: browser_check.cjs fails the script on any console error, such as a panic.
  await tab.goto(`http://127.0.0.1:${port}/?inspect=history&chat=${fixture.long_chat_id}&entry=${middle}`);
  await row.waitFor();
  const requestedAgain = new Promise(resolve => { hold = resolve; });
  await aside.evaluate(element => { element.scrollTop = 0; });
  const late = await requestedAgain;
  await tab.locator("aside").getByText("Agents", { exact: true }).click();
  await tab.locator("aside button").filter({ hasText: "player" }).first().waitFor();
  const answered = tab.waitForResponse(earlierPage);
  await late.continue();
  await answered;
  await tab.evaluate(() => new Promise(requestAnimationFrame));
  await tab.evaluate(() => new Promise(requestAnimationFrame));
});
